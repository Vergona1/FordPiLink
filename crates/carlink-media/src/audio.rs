//! The local PipeWire graph: the virtual sinks and the car-mic source of spec 06 section
//! 7.2, the links between them, and PCM streams to and from named nodes.
//!
//! PipeWire is driven through its own command-line tools (`pw-cli`, `pw-cat`,
//! `pw-link`), spawned as child processes with `XDG_RUNTIME_DIR` taken from the
//! configuration (the daemon may run as a system service). Every call is bounded by a
//! timeout. Raw PCM is 16-bit native endian, interleaved, one `pw-cat` process per stream,
//! killed when the stream is dropped.
//!
//! Start-up does not depend on PipeWire being up: when the nodes cannot be created the
//! graph still exists and a background task keeps trying, then re-checks the nodes so
//! they come back after a PipeWire restart.

use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use carlink_core::config::Config;
use carlink_core::media::{AudioFormat, PcmChunk};
use carlink_core::patience::{Patience, Say};
use carlink_core::services::{AudioNode, LocalAudio};
use carlink_core::shutdown::Shutdown;
use carlink_core::{ServiceError, ServiceResult};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, Command};
use tokio::sync::mpsc;

use crate::error::MediaError;

/// PipeWire comes some seconds after the daemon: no trouble until it lasts this long.
const NODE_PATIENCE: Duration = Duration::from_secs(30);
/// Capacity of the PCM channels, in blocks. Capture drops blocks when it is full; playback
/// back-pressures its producer.
const PCM_QUEUE_BLOCKS: usize = 16;
/// Upper bound for every PipeWire tool call.
const TOOL_TIMEOUT: Duration = Duration::from_secs(3);
/// A `pw-cat` that exits this soon after it was started has failed, not finished.
const EARLY_EXIT_WINDOW: Duration = Duration::from_secs(1);
/// A playback `pw-cat` that takes no byte for this long is stuck (its target is missing or
/// unlinked). It reads in real time, so a healthy one never pauses this long.
const PLAYBACK_STALL: Duration = Duration::from_secs(2);
/// `pw-cat` stderr lines logged per stream.
const STDERR_LINES_LOGGED: usize = 20;
/// Dropped blocks are logged at most this often.
const DROP_LOG_PERIOD: Duration = Duration::from_secs(10);
/// Delays between attempts to create the nodes, in order; the last one repeats.
const NODE_RETRY_BACKOFF: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];
/// Interval of the node check once the nodes exist (they vanish with a PipeWire restart).
const NODE_RECHECK: Duration = Duration::from_secs(30);

/// One virtual node we create at start-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSpec {
    /// PipeWire `node.name`.
    pub name: String,
    /// `media.class`: a sink, or a virtual source.
    pub class: &'static str,
    /// Channels of the node.
    pub channels: u8,
    /// Sample rate of the node.
    pub rate: u32,
    /// The node WirePlumber should select as the default sink (the media sink, so that
    /// Chromium, Waydroid and librespot play into the car).
    pub default_sink: bool,
}

/// The nodes of spec 06 section 7.2, named by the configuration.
pub fn node_specs(cfg: &Config) -> Vec<NodeSpec> {
    let m = &cfg.media;
    vec![
        NodeSpec {
            name: m.media_sink.clone(),
            class: "Audio/Sink",
            channels: 2,
            rate: 48_000,
            default_sink: true,
        },
        NodeSpec {
            name: m.nav_sink.clone(),
            class: "Audio/Sink",
            channels: 2,
            rate: 48_000,
            default_sink: false,
        },
        NodeSpec {
            name: m.alert_sink.clone(),
            class: "Audio/Sink",
            channels: 2,
            rate: 48_000,
            default_sink: false,
        },
        NodeSpec {
            name: m.telephony_sink.clone(),
            class: "Audio/Sink",
            channels: 1,
            rate: 16_000,
            default_sink: false,
        },
        NodeSpec {
            name: m.car_mic_source.clone(),
            class: "Audio/Source/Virtual",
            channels: 1,
            rate: 16_000,
            default_sink: false,
        },
    ]
}

/// `true` for a node name that is safe to put into a PipeWire property string.
pub fn valid_node_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Refuses node names that would break the property strings, and duplicate names.
pub fn validate_node_names(specs: &[NodeSpec]) -> Result<(), MediaError> {
    for (i, spec) in specs.iter().enumerate() {
        if !valid_node_name(&spec.name) {
            return Err(MediaError::Config(format!(
                "audio node name `{}` must use only letters, digits, '_', '.' and '-'",
                spec.name
            )));
        }
        if specs[..i].iter().any(|other| other.name == spec.name) {
            return Err(MediaError::Config(format!(
                "audio node name `{}` is used twice",
                spec.name
            )));
        }
    }
    Ok(())
}

/// Arguments of `pw-cli create-node` for a null node.
pub fn create_node_args(spec: &NodeSpec) -> Vec<String> {
    let position = if spec.channels == 1 {
        "[ MONO ]"
    } else {
        "[ FL FR ]"
    };
    let mut props = format!(
        "{{ factory.name=support.null-audio-sink node.name={} media.class={} object.linger=true \
         audio.rate={} audio.channels={} audio.position={}",
        spec.name, spec.class, spec.rate, spec.channels, position
    );
    if spec.default_sink {
        props.push_str(
            " priority.session=2000 priority.driver=2000 node.description=\"carlink media\"",
        );
    }
    props.push_str(" }");
    vec!["create-node".into(), "adapter".into(), props]
}

/// Extracts `node.name` values from the output of `pw-cli ls Node`.
pub fn parse_node_names(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("node.name = ")?;
            Some(rest.trim_matches('"').to_owned())
        })
        .collect()
}

/// Finds the nodes in the output of `pw-cli info all` whose property `key` equals `value`
/// (ASCII case ignored). Objects start with an `id:` line; changed lines carry a leading
/// `*`; properties are `key = "value"` lines. Nodes without a name are left out.
pub fn parse_nodes_by_property(listing: &str, key: &str, value: &str) -> Vec<AudioNode> {
    #[derive(Default)]
    struct Object {
        is_node: bool,
        name: String,
        media_class: String,
        matches: bool,
    }
    let mut found = Vec::new();
    let mut finish = |object: Object| {
        if object.is_node && object.matches && !object.name.is_empty() {
            found.push(AudioNode {
                name: object.name,
                media_class: object.media_class,
            });
        }
    };
    let mut object = Object::default();
    for line in listing.lines() {
        let line = line.strip_prefix('*').unwrap_or(line).trim();
        if line.starts_with("id: ") {
            finish(std::mem::take(&mut object));
        } else if let Some(kind) = line.strip_prefix("type: ") {
            object.is_node = kind.starts_with("PipeWire:Interface:Node");
        } else if let Some((name, quoted)) = line.split_once(" = ") {
            let text = quoted
                .strip_prefix('"')
                .and_then(|q| q.strip_suffix('"'))
                .unwrap_or(quoted);
            match name {
                "node.name" => object.name = text.to_owned(),
                "media.class" => object.media_class = text.to_owned(),
                _ => {}
            }
            if name == key && text.eq_ignore_ascii_case(value) {
                object.matches = true;
            }
        }
    }
    finish(object);
    found
}

/// The port names of `node` in a `pw-link -o` / `pw-link -i` listing (`node:port` lines).
fn ports_of(listing: &str, node: &str) -> Vec<String> {
    let prefix = format!("{node}:");
    listing
        .lines()
        .filter_map(|line| line.trim().strip_prefix(prefix.as_str()))
        .map(str::to_owned)
        .collect()
}

/// The channel of a port: the text after its last `_` (`FL`, `FR`, `MONO`, ...).
fn channel_of(port: &str) -> &str {
    port.rsplit('_').next().unwrap_or(port)
}

fn is_monitor(port: &str) -> bool {
    port.starts_with("monitor")
}

/// Decides which `pw-link` pairs connect `out_node` to `in_node`, from the two listings.
///
/// * Output ports are the node's non-monitor ports, unless only monitor ports exist (the
///   monitor of a sink is what a sink-to-node link needs to carry).
/// * A single port on either side is linked to every port of the other side (mono to
///   stereo and back).
/// * Otherwise ports pair by channel (`FL` with `FL`, ...).
/// * When no channel matches, ports pair by position.
pub fn plan_links(
    outputs: &str,
    inputs: &str,
    out_node: &str,
    in_node: &str,
) -> Vec<(String, String)> {
    let all_outs = ports_of(outputs, out_node);
    let non_monitor: Vec<String> = all_outs
        .iter()
        .filter(|p| !is_monitor(p))
        .cloned()
        .collect();
    let outs = if non_monitor.is_empty() {
        all_outs
    } else {
        non_monitor
    };
    let ins = ports_of(inputs, in_node);
    if outs.is_empty() || ins.is_empty() {
        return Vec::new();
    }
    let pair = |o: &str, i: &str| (format!("{out_node}:{o}"), format!("{in_node}:{i}"));
    if outs.len() == 1 {
        return ins.iter().map(|i| pair(&outs[0], i)).collect();
    }
    if ins.len() == 1 {
        return outs.iter().map(|o| pair(o, &ins[0])).collect();
    }
    let by_channel: Vec<(String, String)> = outs
        .iter()
        .filter_map(|o| {
            ins.iter()
                .find(|i| channel_of(i) == channel_of(o))
                .map(|i| pair(o, i))
        })
        .collect();
    if !by_channel.is_empty() {
        return by_channel;
    }
    outs.iter()
        .zip(ins.iter())
        .map(|(o, i)| pair(o, i))
        .collect()
}

/// Arguments of a `pw-cat` process for one PCM stream. `--raw` keeps the stream headerless
/// in both directions (without it `pw-cat` reads and writes a sound-file container). A
/// `monitor_sink` record captures the sink's output instead of a source's input.
pub fn pw_cat_args(
    record: bool,
    node: &str,
    format: AudioFormat,
    block_frames: usize,
    monitor_sink: bool,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    args.push(if record { "--record" } else { "--playback" }.into());
    args.push("--raw".into());
    args.push("--target".into());
    args.push(node.into());
    if record && monitor_sink {
        args.push("--properties".into());
        args.push("{ stream.capture.sink = true }".into());
    }
    args.extend([
        "--rate".into(),
        format.sample_rate.to_string(),
        "--channels".into(),
        format.channels.to_string(),
        "--format".into(),
        "s16".into(),
        "--latency".into(),
        block_frames.to_string(),
        "-".into(),
    ]);
    args
}

/// PCM access to the local PipeWire graph.
#[derive(Debug)]
pub struct AudioGraph {
    cfg: Arc<Config>,
    /// Our nodes were there at the last look.
    ready: AtomicBool,
}

impl AudioGraph {
    /// Returns at once; a background task creates the null sinks and the car-mic source
    /// that do not exist yet, as soon as PipeWire is reachable, and re-checks them
    /// periodically until `shutdown`. Existing nodes are left alone, so this can run at
    /// every start. The nodes are created with `object.linger`, so they outlive this
    /// process.
    ///
    /// Only an invalid configuration (an unusable or duplicate node name) is an error.
    pub async fn start(
        cfg: Arc<Config>,
        shutdown: Shutdown,
    ) -> Result<Arc<AudioGraph>, MediaError> {
        let specs = node_specs(&cfg);
        validate_node_names(&specs)?;
        let graph = Arc::new(Self {
            cfg,
            ready: AtomicBool::new(false),
        });
        // Not awaited: a PipeWire that is just starting answers late, and the link to the
        // car must not wait for it.
        tokio::spawn(graph.clone().keep_nodes(specs, shutdown));
        Ok(graph)
    }

    /// Background task: creates missing nodes with backoff until they exist, then checks
    /// them every [`NODE_RECHECK`].
    async fn keep_nodes(self: Arc<Self>, specs: Vec<NodeSpec>, mut shutdown: Shutdown) {
        let mut failures = 0usize;
        let mut patience = Patience::new(NODE_PATIENCE);
        loop {
            let ensured = tokio::select! {
                () = shutdown.wait() => break,
                ensured = self.ensure_nodes(&specs) => ensured,
            };
            let was_ready = self.ready.swap(ensured.is_ok(), Ordering::Relaxed);
            let wait = match ensured {
                Ok(()) => {
                    if !was_ready {
                        tracing::info!("virtual audio nodes are ready");
                    }
                    failures = 0;
                    patience.over();
                    NODE_RECHECK
                }
                Err(e) => {
                    match patience.failed(false) {
                        Say::Info => {
                            tracing::info!(error = %e, "virtual audio nodes not ready yet; trying again");
                        }
                        Say::Warn => {
                            tracing::warn!(error = %e, "virtual audio nodes are missing; trying again");
                        }
                        Say::Quiet => {
                            tracing::debug!(error = %e, "virtual audio nodes still unavailable");
                        }
                    }
                    failures = failures.saturating_add(1);
                    NODE_RETRY_BACKOFF[(failures - 1).min(NODE_RETRY_BACKOFF.len() - 1)]
                }
            };
            tokio::select! {
                () = shutdown.wait() => break,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// Creates the nodes of `specs` that PipeWire does not list yet.
    async fn ensure_nodes(&self, specs: &[NodeSpec]) -> Result<(), MediaError> {
        let existing = parse_node_names(&self.pw_cli_output(&["ls", "Node"]).await?);
        for spec in specs {
            if existing.contains(&spec.name) {
                continue;
            }
            let args = create_node_args(spec);
            self.run_tool("pw-cli", &self.cfg.media.pw_cli_path, &args)
                .await?;
            tracing::info!(node = %spec.name, class = spec.class, "created virtual audio node");
        }
        Ok(())
    }

    /// Links the ports of `output_node` to those of `input_node` (see [`plan_links`]). A
    /// link that already exists is not an error, so the call can be repeated.
    pub async fn link(&self, output_node: &str, input_node: &str) -> Result<(), MediaError> {
        let outputs = self.pw_link_list("-o").await?;
        let inputs = self.pw_link_list("-i").await?;
        let plan = plan_links(&outputs, &inputs, output_node, input_node);
        if plan.is_empty() {
            return Err(MediaError::Audio(format!(
                "no matching ports between `{output_node}` and `{input_node}`"
            )));
        }
        for (out_port, in_port) in &plan {
            let args = [out_port.clone(), in_port.clone()];
            let output = self
                .run_output("pw-link", &self.cfg.media.pw_link_path, &args)
                .await?;
            if output.status.success() {
                continue;
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.contains("File exists") {
                return Err(MediaError::Audio(format!(
                    "pw-link {out_port} {in_port} exited with {}: {}",
                    output.status,
                    stderr.trim()
                )));
            }
        }
        Ok(())
    }

    /// A `pw-*` command with the bounded-call defaults: stdin closed, killed if dropped,
    /// and `XDG_RUNTIME_DIR` set from the configuration when it is given.
    fn tool(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.stdin(Stdio::null()).kill_on_drop(true);
        if let Some(dir) = &self.cfg.media.xdg_runtime_dir {
            cmd.env("XDG_RUNTIME_DIR", dir);
        }
        cmd
    }

    /// Runs a tool to completion within [`TOOL_TIMEOUT`] and returns its output.
    async fn run_output(
        &self,
        tool: &'static str,
        program: &Path,
        args: &[String],
    ) -> Result<Output, MediaError> {
        let mut cmd = self.tool(program);
        cmd.args(args);
        match tokio::time::timeout(TOOL_TIMEOUT, cmd.output()).await {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(source)) => Err(MediaError::Io { what: tool, source }),
            Err(_) => Err(MediaError::Timeout(format!(
                "{tool} did not finish within {} s",
                TOOL_TIMEOUT.as_secs()
            ))),
        }
    }

    /// Runs a tool and requires success.
    async fn run_tool(
        &self,
        tool: &'static str,
        program: &Path,
        args: &[String],
    ) -> Result<(), MediaError> {
        let output = self.run_output(tool, program, args).await?;
        if output.status.success() {
            Ok(())
        } else {
            Err(MediaError::Audio(format!(
                "{tool} exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }

    async fn pw_cli_output(&self, args: &[&str]) -> Result<String, MediaError> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let output = self
            .run_output("pw-cli", &self.cfg.media.pw_cli_path, &owned)
            .await?;
        if !output.status.success() {
            return Err(MediaError::Audio(format!(
                "pw-cli {} exited with {}",
                args.join(" "),
                output.status
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    async fn pw_link_list(&self, flag: &str) -> Result<String, MediaError> {
        let output = self
            .run_output("pw-link", &self.cfg.media.pw_link_path, &[flag.to_owned()])
            .await?;
        if !output.status.success() {
            return Err(MediaError::Audio(format!(
                "pw-link {flag} exited with {}",
                output.status
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// `true` when `node` is one of the configured sinks (its monitor is what a record of
    /// the sink carries).
    fn is_sink_name(&self, node: &str) -> bool {
        let m = &self.cfg.media;
        [&m.media_sink, &m.nav_sink, &m.alert_sink, &m.telephony_sink]
            .iter()
            .any(|s| s.as_str() == node)
    }
}

/// Writes `bytes`, giving up when the reader takes nothing for `stall`. A long block is
/// fine as long as it keeps moving.
async fn write_unless_stalled(
    out: &mut (impl AsyncWrite + Unpin),
    mut bytes: &[u8],
    stall: Duration,
) -> std::io::Result<()> {
    while !bytes.is_empty() {
        let written = tokio::time::timeout(stall, out.write(bytes))
            .await
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
        if written == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[written..];
    }
    Ok(())
}

/// Logs the first lines a `pw-cat` writes to stderr.
fn log_stderr(stream: &'static str, stderr: ChildStderr) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut logged = 0usize;
        while let Ok(Some(line)) = lines.next_line().await {
            if logged < STDERR_LINES_LOGGED {
                logged += 1;
                tracing::warn!(stream, "pw-cat: {line}");
            }
        }
    });
}

#[async_trait]
impl LocalAudio for AudioGraph {
    async fn capture(
        &self,
        node: &str,
        format: AudioFormat,
    ) -> ServiceResult<mpsc::Receiver<PcmChunk>> {
        if !format.is_valid() {
            return Err(ServiceError::invalid("unsupported PCM format"));
        }
        // Without its target `pw-cat` may record another node.
        if self.is_sink_name(node) && !self.ready.load(Ordering::Relaxed) {
            return Err(ServiceError::unavailable("the audio nodes are not ready"));
        }
        let block = block_frames(&self.cfg, format);
        let args = pw_cat_args(true, node, format, block, self.is_sink_name(node));
        let mut child = self
            .tool(&self.cfg.media.pw_cat_path)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| ServiceError::unavailable(format!("pw-cat: {e}")))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| ServiceError::backend("pw-cat has no stdout"))?;
        if let Some(stderr) = child.stderr.take() {
            log_stderr("record", stderr);
        }
        let (tx, rx) = mpsc::channel(PCM_QUEUE_BLOCKS);
        let mut block_bytes = vec![0u8; block * usize::from(format.channels) * 2];
        let node_name = node.to_owned();
        tokio::spawn(async move {
            let started = Instant::now();
            let mut drops = DropCounter::new(started);
            loop {
                if let Some(dropped) = drops.due(Instant::now()) {
                    tracing::info!(node = %node_name, dropped, "capture is not keeping up; blocks dropped");
                }
                tokio::select! {
                    () = tx.closed() => break,
                    status = child.wait() => {
                        if started.elapsed() < EARLY_EXIT_WINDOW {
                            tracing::error!(node = %node_name, ?status, "pw-cat exited right after it started");
                        } else {
                            tracing::warn!(node = %node_name, ?status, "pw-cat stopped");
                        }
                        break;
                    }
                    read = stdout.read_exact(&mut block_bytes) => {
                        if read.is_err() {
                            break;
                        }
                        let chunk = PcmChunk::from_le_bytes(format, &block_bytes);
                        match tx.try_send(chunk) {
                            Ok(()) => drops.passed(),
                            // Live capture never queues: a late block is worthless.
                            Err(mpsc::error::TrySendError::Full(_)) => drops.dropped(),
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                }
            }
            // The child is killed when this task ends (kill_on_drop).
        });
        Ok(rx)
    }

    async fn playback(
        &self,
        node: &str,
        format: AudioFormat,
    ) -> ServiceResult<mpsc::Sender<PcmChunk>> {
        if !format.is_valid() {
            return Err(ServiceError::invalid("unsupported PCM format"));
        }
        let block = block_frames(&self.cfg, format);
        let args = pw_cat_args(false, node, format, block, false);
        let mut child = self
            .tool(&self.cfg.media.pw_cat_path)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| ServiceError::unavailable(format!("pw-cat: {e}")))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| ServiceError::backend("pw-cat has no stdin"))?;
        if let Some(stderr) = child.stderr.take() {
            log_stderr("playback", stderr);
        }
        let (tx, mut rx) = mpsc::channel::<PcmChunk>(PCM_QUEUE_BLOCKS);
        let node_name = node.to_owned();
        tokio::spawn(async move {
            let started = Instant::now();
            let mut bytes = Vec::new();
            let mut warned = false;
            loop {
                tokio::select! {
                    status = child.wait() => {
                        if started.elapsed() < EARLY_EXIT_WINDOW {
                            tracing::error!(node = %node_name, ?status, "pw-cat exited right after it started");
                        } else {
                            tracing::warn!(node = %node_name, ?status, "pw-cat stopped");
                        }
                        break;
                    }
                    chunk = rx.recv() => {
                        let Some(chunk) = chunk else { break };
                        if chunk.format != format {
                            if !warned {
                                warned = true;
                                tracing::warn!(node = %node_name, "PCM block format does not match the stream; blocks skipped");
                            }
                            continue;
                        }
                        bytes.clear();
                        chunk.write_le_bytes(&mut bytes);
                        match write_unless_stalled(&mut stdin, &bytes, PLAYBACK_STALL).await {
                            Ok(()) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                                tracing::warn!(node = %node_name, "pw-cat is not taking audio; closing the stream");
                                // Returning drops the receiver, which tells the producer,
                                // and the child, which kills it.
                                return;
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
            drop(rx);
            let _ = stdin.shutdown().await;
            // `pw-cat` finishes when its input is closed, not before.
            drop(stdin);
            // Let the last block play out before the kill-on-drop.
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
        });
        Ok(tx)
    }

    async fn find_nodes(&self, pattern: &str) -> ServiceResult<Vec<String>> {
        let listing = self
            .pw_cli_output(&["ls", "Node"])
            .await
            .map_err(ServiceError::from)?;
        Ok(parse_node_names(&listing)
            .into_iter()
            .filter(|n| n.contains(pattern))
            .collect())
    }

    async fn find_nodes_by_property(
        &self,
        key: &str,
        value: &str,
    ) -> ServiceResult<Vec<AudioNode>> {
        // `ls` prints only a few properties; `info` prints all of them.
        let listing = self
            .pw_cli_output(&["info", "all"])
            .await
            .map_err(ServiceError::from)?;
        Ok(parse_nodes_by_property(&listing, key, value))
    }
}

/// Counts the blocks that found a queue full, for one log line per period.
#[derive(Debug)]
pub struct DropCounter {
    since: Instant,
    passed: u64,
    dropped: u64,
}

impl DropCounter {
    /// Starts the first period at `now`.
    pub fn new(now: Instant) -> Self {
        Self {
            since: now,
            passed: 0,
            dropped: 0,
        }
    }

    /// A block got through.
    pub fn passed(&mut self) {
        self.passed += 1;
    }

    /// A block found the queue full.
    pub fn dropped(&mut self) {
        self.dropped += 1;
    }

    /// At the end of a period, the blocks lost in it, if any. When none got
    /// through nobody was listening (no car), and that is no fault.
    pub fn due(&mut self, now: Instant) -> Option<u64> {
        if now.saturating_duration_since(self.since) < DROP_LOG_PERIOD {
            return None;
        }
        let ended = std::mem::replace(self, Self::new(now));
        (ended.dropped > 0 && ended.passed > 0).then_some(ended.dropped)
    }
}

/// Whether media audio is currently worth sending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// Audible audio, or silence shorter than the limit.
    Open,
    /// Digital silence has lasted at least the configured limit.
    Closed,
}

/// Tracks continuous digital silence of the media sink (`media.silence_gate_ms`). The
/// caller decides what a closed gate means; the RTP stream is never torn down, because
/// the car expects packets while a stream is set up (spec 03 section 11.2).
///
/// It starts closed: an empty sink gives silence, and nothing was heard yet.
#[derive(Debug, Clone)]
pub struct SilenceGate {
    limit_us: u64,
    silent_us: u64,
}

impl SilenceGate {
    /// A gate with the limit in milliseconds (0: never closes).
    pub fn new(silence_gate_ms: u32) -> Self {
        let limit_us = u64::from(silence_gate_ms) * 1_000;
        Self {
            limit_us,
            silent_us: limit_us,
        }
    }

    /// Accounts for one block and returns the gate state after it.
    pub fn observe(&mut self, chunk: &PcmChunk) -> Gate {
        if self.limit_us == 0 {
            return Gate::Open;
        }
        if chunk.samples.iter().all(|s| *s == 0) {
            self.silent_us = self.silent_us.saturating_add(chunk.duration_us());
        } else {
            self.silent_us = 0;
        }
        if self.silent_us >= self.limit_us {
            Gate::Closed
        } else {
            Gate::Open
        }
    }
}

/// Frames per `pw-cat` block for the configured block length, clamped to 5..=100 ms so a
/// zero or huge configured value cannot make the stream spin or stall.
fn block_frames(cfg: &Config, format: AudioFormat) -> usize {
    let ms = cfg.media.audio_block_ms.clamp(5, 100);
    format.samples_for_ms(ms) / usize::from(format.channels.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_specs_follow_the_configured_names() {
        let mut cfg = Config::default();
        cfg.media.media_sink = "x_media".into();
        let specs = node_specs(&cfg);
        assert_eq!(specs.len(), 5);
        assert_eq!(specs[0].name, "x_media");
        assert_eq!(specs[4].class, "Audio/Source/Virtual");
        assert_eq!(specs[3].rate, 16_000);
        assert!(validate_node_names(&specs).is_ok());
    }

    #[test]
    fn node_names_are_validated() {
        assert!(valid_node_name("carlink_media"));
        assert!(valid_node_name("a.b-c_9"));
        assert!(!valid_node_name(""));
        assert!(!valid_node_name("has space"));
        assert!(!valid_node_name("x} { evil"));
        let mut cfg = Config::default();
        cfg.media.nav_sink = "carlink media".into();
        assert!(validate_node_names(&node_specs(&cfg)).is_err());
        let mut dup = Config::default();
        dup.media.nav_sink = dup.media.media_sink.clone();
        assert!(validate_node_names(&node_specs(&dup)).is_err());
    }

    #[tokio::test]
    async fn the_start_does_not_wait_for_pipewire() {
        let mut cfg = Config::default();
        // Any program that exists: its answer takes longer than one poll.
        cfg.media.pw_cli_path = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" }.into();
        let sink = cfg.media.media_sink.clone();
        let (_handle, shutdown) = carlink_core::ShutdownHandle::new();
        let start = AudioGraph::start(Arc::new(cfg), shutdown);
        let graph = tokio::time::timeout(Duration::ZERO, start)
            .await
            .expect("returns at once")
            .unwrap();
        let early = graph.capture(&sink, AudioFormat::MEDIA).await;
        assert_eq!(early.unwrap_err().kind(), "unavailable");
    }

    #[test]
    fn create_node_command_is_well_formed() {
        let spec = NodeSpec {
            name: "carlink_tel_out".into(),
            class: "Audio/Sink",
            channels: 1,
            rate: 16_000,
            default_sink: false,
        };
        let args = create_node_args(&spec);
        assert_eq!(args[0], "create-node");
        assert!(args[2].contains("node.name=carlink_tel_out"));
        assert!(args[2].contains("audio.position=[ MONO ]"));
        assert!(args[2].starts_with("{ ") && args[2].ends_with(" }"));
        assert!(!args[2].contains("priority.session"));
    }

    #[test]
    fn the_media_sink_is_made_the_default() {
        let media = node_specs(&Config::default()).remove(0);
        assert!(media.default_sink);
        let args = create_node_args(&media);
        assert!(args[2].contains("priority.session=2000"));
        assert!(args[2].contains("priority.driver=2000"));
        assert!(args[2].contains("node.description=\"carlink media\""));
        assert!(args[2].starts_with("{ ") && args[2].ends_with(" }"));
    }

    #[test]
    fn node_names_are_parsed_from_pw_cli() {
        let listing = "\tid 52, type PipeWire:Interface:Node/3\n\t\tnode.name = \"carlink_media\"\n\t\tnode.description = \"x\"\n\tid 60\n\t\tnode.name = \"alsa_output\"\n";
        assert_eq!(
            parse_node_names(listing),
            vec!["carlink_media", "alsa_output"]
        );
        assert!(parse_node_names("").is_empty());
    }

    #[test]
    fn nodes_are_found_by_property() {
        let listing = [
            "\tid: 30",
            "\tpermissions: rwxm",
            "\ttype: PipeWire:Interface:Device/3",
            "*\tproperties:",
            "*\t\tapi.bluez5.address = \"AA:BB:CC:00:11:22\"",
            "*\t\tnode.name = \"not_a_node\"",
            "\tid: 52",
            "\tpermissions: rwxm",
            "\ttype: PipeWire:Interface:Node/3",
            "*\tinput ports: 0/0",
            "*\tstate: \"suspended\"",
            "*\tproperties:",
            "*\t\tapi.bluez5.address = \"AA:BB:CC:00:11:22\"",
            "*\t\tnode.name = \"bluez_input.x\"",
            "*\t\tmedia.class = \"Audio/Source\"",
            "*\tparams: (1)",
            "*\t  3 (Spa:Enum:ParamId:EnumFormat) r-",
            "\tid: 53",
            "\ttype: PipeWire:Interface:Node/3",
            " \tproperties:",
            " \t\tnode.name = \"bluez_output.x\"",
            " \t\tapi.bluez5.address = \"AA:BB:CC:00:11:22\"",
            "\tid: 54",
            "\ttype: PipeWire:Interface:Node/3",
            "*\t\tnode.name = \"carlink_media\"",
            "*\t\tmedia.class = \"Audio/Sink\"",
        ]
        .join("\n");
        let node = |name: &str, class: &str| AudioNode {
            name: name.into(),
            media_class: class.into(),
        };
        assert_eq!(
            parse_nodes_by_property(&listing, "api.bluez5.address", "aa:bb:cc:00:11:22"),
            vec![
                node("bluez_input.x", "Audio/Source"),
                node("bluez_output.x", "")
            ],
            "the device is not a node; the case of the address is ignored"
        );
        assert_eq!(
            parse_nodes_by_property(&listing, "media.class", "Audio/Sink"),
            vec![node("carlink_media", "Audio/Sink")]
        );
        assert!(parse_nodes_by_property(&listing, "api.bluez5.address", "AA").is_empty());
        assert!(parse_nodes_by_property("", "node.name", "").is_empty());
    }

    #[tokio::test]
    async fn a_reader_that_stops_ends_the_write() {
        // Nobody reads the other end.
        let (mut stuck, _other_end) = tokio::io::duplex(4);
        let err = write_unless_stalled(&mut stuck, &[0; 16], Duration::from_millis(50))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn a_slow_reader_gets_a_long_block() {
        let (mut out, mut other_end) = tokio::io::duplex(4);
        let reader = tokio::spawn(async move {
            let mut got = Vec::new();
            let mut piece = [0u8; 4];
            while let Ok(n @ 1..) = other_end.read(&mut piece).await {
                got.extend_from_slice(&piece[..n]);
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            got
        });
        let block: Vec<u8> = (0..40).collect();
        // The whole block takes longer than the stall limit; no single step does.
        write_unless_stalled(&mut out, &block, Duration::from_millis(250))
            .await
            .unwrap();
        drop(out);
        assert_eq!(reader.await.unwrap(), block);
    }

    #[test]
    fn pw_cat_arguments_for_both_directions() {
        let rec = pw_cat_args(true, "carlink_media", AudioFormat::MEDIA, 480, true);
        assert_eq!(rec[0], "--record");
        assert!(rec.contains(&"--raw".to_string()));
        assert!(rec.contains(&"{ stream.capture.sink = true }".to_string()));
        assert_eq!(rec.last().map(String::as_str), Some("-"));
        let play = pw_cat_args(
            false,
            "carlink_tel_out",
            AudioFormat::TELEPHONY_8K,
            80,
            false,
        );
        assert_eq!(play[0], "--playback");
        assert!(play.contains(&"--raw".to_string()));
        assert!(!play.contains(&"--properties".to_string()));
        assert!(play.windows(2).any(|w| w[0] == "--rate" && w[1] == "8000"));
    }

    #[test]
    fn stream_property_is_set_only_for_sinks() {
        let source = pw_cat_args(true, "carlink_car_mic", AudioFormat::SPEECH_16K, 160, false);
        assert!(!source.contains(&"--properties".to_string()));
    }

    #[test]
    fn links_pair_a_sink_monitor_with_a_sink() {
        let outputs = "carlink_media:monitor_FL\ncarlink_media:monitor_FR\n";
        let inputs = "carlink_nav:playback_FL\ncarlink_nav:playback_FR\n";
        let plan = plan_links(outputs, inputs, "carlink_media", "carlink_nav");
        assert_eq!(
            plan,
            vec![
                (
                    "carlink_media:monitor_FL".to_string(),
                    "carlink_nav:playback_FL".to_string()
                ),
                (
                    "carlink_media:monitor_FR".to_string(),
                    "carlink_nav:playback_FR".to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_mono_source_feeds_a_mono_stream() {
        let outputs = "carlink_car_mic:capture_MONO\n";
        let inputs = "bluez_output.hf:playback_MONO\n";
        let plan = plan_links(outputs, inputs, "carlink_car_mic", "bluez_output.hf");
        assert_eq!(
            plan,
            vec![(
                "carlink_car_mic:capture_MONO".to_string(),
                "bluez_output.hf:playback_MONO".to_string()
            )]
        );
    }

    #[test]
    fn mono_feeds_every_port_of_a_stereo_node() {
        let outputs = "bluez_input.hf:capture_MONO\n";
        let inputs = "carlink_tel_out:playback_FL\ncarlink_tel_out:playback_FR\n";
        let plan = plan_links(outputs, inputs, "bluez_input.hf", "carlink_tel_out");
        assert_eq!(plan.len(), 2);
        assert!(plan.iter().all(|(o, _)| o == "bluez_input.hf:capture_MONO"));
    }

    #[test]
    fn no_ports_means_no_links() {
        assert!(plan_links("", "", "a", "b").is_empty());
        assert!(plan_links("a:monitor_FL\n", "", "a", "b").is_empty());
        assert!(plan_links("other:capture_MONO\n", "b:playback_MONO\n", "a", "b").is_empty());
    }

    #[test]
    fn dropped_blocks_are_told_once_per_period() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut drops = DropCounter::new(start);
        drops.passed();
        drops.dropped();
        drops.dropped();
        assert_eq!(drops.due(at(9)), None, "not yet");
        assert_eq!(drops.due(at(10)), Some(2));
        drops.passed();
        assert_eq!(drops.due(at(20)), None, "nothing was lost");
        drops.dropped();
        assert_eq!(drops.due(at(30)), None, "nobody was listening");
    }

    #[test]
    fn silence_gate_closes_after_the_limit_and_reopens_on_sound() {
        let silent = PcmChunk::silence(AudioFormat::MEDIA, 24_000); // 500 ms
        let loud = PcmChunk::new(AudioFormat::MEDIA, vec![1000; 48_000]);
        let mut gate = SilenceGate::new(800);
        assert_eq!(gate.observe(&silent), Gate::Closed, "nothing heard yet");
        for _ in 0..2 {
            assert_eq!(gate.observe(&loud), Gate::Open);
            assert_eq!(gate.observe(&silent), Gate::Open);
            assert_eq!(gate.observe(&silent), Gate::Closed);
        }
        let mut never = SilenceGate::new(0);
        assert_eq!(never.observe(&silent), Gate::Open);
        assert_eq!(never.observe(&silent), Gate::Open);
    }

    #[test]
    fn block_frames_follow_the_block_length() {
        let cfg = Config::default();
        assert_eq!(block_frames(&cfg, AudioFormat::MEDIA), 480);
        assert_eq!(block_frames(&cfg, AudioFormat::SPEECH_16K), 160);
    }

    #[test]
    fn a_zero_block_length_is_clamped() {
        let mut cfg = Config::default();
        cfg.media.audio_block_ms = 0;
        assert_eq!(
            block_frames(&cfg, AudioFormat::MEDIA),
            240,
            "5 ms at 48 kHz"
        );
        cfg.media.audio_block_ms = 10_000;
        assert_eq!(
            block_frames(&cfg, AudioFormat::MEDIA),
            4_800,
            "100 ms at 48 kHz"
        );
    }
}
