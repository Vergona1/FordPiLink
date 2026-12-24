//! Runs external programs with an argument vector (never through a shell),
//! a timeout, and bounded captured output.

use std::ffi::{OsStr, OsString};
use std::process::Stdio;
use std::time::Duration;

use carlink_core::ServiceError;
use carlink_core::config::MediaConfig;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

/// Captured output is cut to this many bytes before it reaches a log or error.
pub const MAX_CAPTURE: usize = 8 * 1024;

/// Capture limit for `waydroid app list`, which prints every package.
pub const APP_LIST_CAPTURE: usize = 256 * 1024;

/// Environment variables added to a child on top of the inherited ones.
///
/// The Wayland clients this crate starts (Chromium, Waydroid) must reach the
/// compositor named in the configuration, not whatever the daemon happened to
/// inherit. [`ChildEnv::session`] builds that list; [`ChildEnv::inherit`] adds
/// nothing and is what the `sudo -n carlink-intent` calls use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildEnv {
    vars: Vec<(&'static str, OsString)>,
}

impl ChildEnv {
    /// No additions: the child sees the daemon's environment unchanged.
    pub const fn inherit() -> Self {
        Self { vars: Vec::new() }
    }

    /// The session environment of the car's compositor: `WAYLAND_DISPLAY`
    /// always, `XDG_RUNTIME_DIR` when the configuration names one (otherwise
    /// the inherited value stays). A daemon started as a system service has no
    /// D-Bus session address either, and Waydroid does not start a session
    /// without one: it is then the standard socket in that runtime directory.
    pub fn session(media: &MediaConfig) -> Self {
        Self::session_with(
            media,
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some(),
        )
    }

    fn session_with(media: &MediaConfig, has_bus_address: bool) -> Self {
        let mut vars = vec![(
            "WAYLAND_DISPLAY",
            OsString::from(media.wayland_display.as_str()),
        )];
        if let Some(dir) = media.xdg_runtime_dir.as_ref() {
            vars.push(("XDG_RUNTIME_DIR", dir.clone().into_os_string()));
            if !has_bus_address {
                let mut address = OsString::from("unix:path=");
                address.push(dir.join("bus"));
                vars.push(("DBUS_SESSION_BUS_ADDRESS", address));
            }
        }
        Self { vars }
    }

    /// The additions as `(name, value)` pairs.
    pub fn pairs(&self) -> impl Iterator<Item = (&'static str, &OsStr)> {
        self.vars.iter().map(|(k, v)| (*k, v.as_os_str()))
    }
}

/// Result of a finished program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdOutput {
    /// Exit status was zero.
    pub success: bool,
    /// Standard output (lossy UTF-8, bounded).
    pub stdout: String,
    /// Standard error (lossy UTF-8, bounded).
    pub stderr: String,
}

/// Reads at most `cap` bytes of a pipe into memory and discards the rest, so
/// the child never blocks on a full pipe and the capture stays bounded.
async fn read_bounded<R: AsyncRead + Unpin>(pipe: Option<R>, cap: usize) -> String {
    let Some(pipe) = pipe else {
        return String::new();
    };
    let mut kept = Vec::new();
    let mut head = pipe.take(cap as u64);
    let _ = head.read_to_end(&mut kept).await;
    let mut rest = head.into_inner();
    let _ = tokio::io::copy(&mut rest, &mut tokio::io::sink()).await;
    String::from_utf8_lossy(&kept).into_owned()
}

/// Runs `program` with `args`, optionally feeding `stdin`, and waits at most `timeout`.
pub async fn run(
    program: &str,
    args: &[&str],
    env: &ChildEnv,
    stdin: Option<&str>,
    timeout: Duration,
) -> Result<CmdOutput, ServiceError> {
    run_capped(program, args, env, stdin, timeout, MAX_CAPTURE).await
}

/// [`run`] with an explicit capture limit for each of stdout and stderr.
pub async fn run_capped(
    program: &str,
    args: &[&str],
    env: &ChildEnv,
    stdin: Option<&str>,
    timeout: Duration,
    cap: usize,
) -> Result<CmdOutput, ServiceError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .envs(env.pairs())
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| spawn_error(program, &e))?;
    let input = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let work = async {
        let feed = async {
            if let (Some(text), Some(mut pipe)) = (stdin, input) {
                // The child may exit before reading everything; that is not an error here.
                let _ = pipe.write_all(text.as_bytes()).await;
                let _ = pipe.shutdown().await;
            }
        };
        let (status, out, err, ()) = tokio::join!(
            child.wait(),
            read_bounded(stdout, cap),
            read_bounded(stderr, cap),
            feed
        );
        status.map(|s| CmdOutput {
            success: s.success(),
            stdout: out,
            stderr: err,
        })
    };
    // On a timeout the future is dropped, which drops the pipes; the child is
    // killed when `child` goes out of scope (`kill_on_drop`).
    match tokio::time::timeout(timeout, work).await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => Err(ServiceError::backend(format!("{program}: {e}"))),
        Err(_) => Err(ServiceError::timeout(format!("{program} did not finish"))),
    }
}

/// Starts `program` and leaves it running (sessions and windows).
pub fn spawn_detached(program: &str, args: &[&str], env: &ChildEnv) -> Result<Child, ServiceError> {
    spawn(program, args, env, false)
}

/// Starts `program`; it is killed when the returned handle is dropped.
pub fn spawn_owned(program: &str, args: &[&str], env: &ChildEnv) -> Result<Child, ServiceError> {
    spawn(program, args, env, true)
}

fn spawn(
    program: &str,
    args: &[&str],
    env: &ChildEnv,
    kill_on_drop: bool,
) -> Result<Child, ServiceError> {
    Command::new(program)
        .args(args)
        .envs(env.pairs())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(kill_on_drop)
        .spawn()
        .map_err(|e| spawn_error(program, &e))
}

fn spawn_error(program: &str, e: &std::io::Error) -> ServiceError {
    if e.kind() == std::io::ErrorKind::NotFound {
        ServiceError::unavailable(format!("{program} is not installed"))
    } else {
        ServiceError::backend(format!("{program}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn session_env_names_the_configured_compositor() {
        let media = MediaConfig {
            wayland_display: "wayland-carlink".into(),
            xdg_runtime_dir: Some(PathBuf::from("/run/user/1000")),
            ..MediaConfig::default()
        };
        let env = ChildEnv::session_with(&media, true);
        let pairs: Vec<(&str, &OsStr)> = env.pairs().collect();
        assert_eq!(
            pairs,
            vec![
                ("WAYLAND_DISPLAY", OsStr::new("wayland-carlink")),
                ("XDG_RUNTIME_DIR", OsStr::new("/run/user/1000")),
            ]
        );
        // Without an inherited session bus the standard socket is named.
        let env = ChildEnv::session_with(&media, false);
        let (name, value) = env.pairs().last().unwrap();
        assert_eq!(name, "DBUS_SESSION_BUS_ADDRESS");
        let bus = PathBuf::from("/run/user/1000").join("bus");
        assert_eq!(
            value.to_string_lossy(),
            format!("unix:path={}", bus.display())
        );
    }

    #[test]
    fn session_env_leaves_the_runtime_dir_inherited_when_unset() {
        let media = MediaConfig {
            wayland_display: "wayland-7".into(),
            xdg_runtime_dir: None,
            ..MediaConfig::default()
        };
        let env = ChildEnv::session(&media);
        let pairs: Vec<(&str, &OsStr)> = env.pairs().collect();
        assert_eq!(pairs, vec![("WAYLAND_DISPLAY", OsStr::new("wayland-7"))]);
        assert_eq!(ChildEnv::inherit().pairs().count(), 0);
    }

    #[tokio::test]
    async fn capture_is_bounded_and_the_rest_is_discarded() {
        let big = vec![b'x'; 100_000];
        let text = read_bounded(Some(big.as_slice()), 1_000).await;
        assert_eq!(text.len(), 1_000);
        assert_eq!(read_bounded(None::<&[u8]>, 10).await, "");
    }

    #[tokio::test]
    async fn missing_program_is_reported_as_not_installed() {
        let err = run(
            "carlink-no-such-program",
            &[],
            &ChildEnv::inherit(),
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ServiceError::Unavailable(_)));
    }
}
