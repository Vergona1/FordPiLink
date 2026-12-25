//! Wayland screen capture of the headless compositor's output.
//!
//! * `ext-image-copy-capture-v1` when the compositor offers it (Auto prefers it): one
//!   persistent session, one frame object per capture.
//! * `wlr-screencopy-unstable-v1` otherwise: one frame object per capture.
//!
//! Both copy into a `wl_shm` buffer, a memfd mapped into this process; the pixels are never
//! copied here. There are three buffers, so the next picture can be asked for while the
//! last one is still encoded. A buffer is written to again only when its frame is dropped.
//! For each buffer the source knows which part is out of date and asks for that part too.
//!
//! Capture is demand driven: [`FrameSource::next_frame`] requests one frame and waits for
//! it, so a static screen costs nothing. A request that is not answered within the timeout
//! stays in flight and is picked up by the next call, so an update the compositor has
//! already copied is never thrown away and an idle screen does not create a frame object
//! per poll.
//!
//! Tolerance for protocol sets that are unconfirmed on the Pi (spec 05 section 4.1):
//! `zwlr_screencopy_manager_v1` version 1 has no `copy_with_damage`, so `copy` is used;
//! outputs without a `name` event (`wl_output` below version 4) are still captured (the
//! first one); the ext session's buffer format is the first advertised one this crate can
//! convert.
//!
//! Output geometry: at connect the output `media.output_name` (or the first output) is
//! switched to the requested mode through `wlr-output-management-unstable-v1`, when its
//! current mode differs. The video worker crops larger frames and pads smaller ones, the
//! latter with a warning that names both sizes.

#![allow(unsafe_code)]

use std::ops::ControlFlow;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, Instant};

use carlink_core::config::{CaptureBackend, MediaConfig};
use carlink_core::media::PixelFormat;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, event_created_child};
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use wayland_protocols::ext::image_capture_source::v1::client::ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1;
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::{
    self, ExtImageCopyCaptureFrameV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::{
    self, ExtImageCopyCaptureManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_session_v1::{
    self, ExtImageCopyCaptureSessionV1,
};
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1;
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_configuration_v1::{
    self, ZwlrOutputConfigurationV1,
};
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_head_v1::{
    self, ZwlrOutputHeadV1,
};
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_manager_v1::{
    self, ZwlrOutputManagerV1,
};
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_mode_v1::{
    self, ZwlrOutputModeV1,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_frame_v1::{
    self, ZwlrScreencopyFrameV1,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;

use super::{
    BUFFERS, CapturedFrame, Damage, FailureRun, FrameSource, OutputMode, Pixels, apply_twice,
    drawn_at, mark_filled, wire_time,
};
use crate::error::MediaError;

/// How long a mode change may take to be acknowledged.
const CONFIGURE_WAIT: Duration = Duration::from_secs(2);
/// How long a session may take to finish a new set of buffer constraints at connect.
const SESSION_WAIT: Duration = Duration::from_secs(5);

/// Which capture protocol is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    ExtImageCopy,
    WlrScreencopy,
}

/// An output-management head: a physical or virtual output and its current mode.
#[derive(Debug, Clone)]
struct HeadState {
    head: ZwlrOutputHeadV1,
    name: Option<String>,
    current_mode: Option<ZwlrOutputModeV1>,
    enabled: bool,
}

/// A mode of a head: its size.
#[derive(Debug, Clone)]
struct ModeState {
    mode: ZwlrOutputModeV1,
    width: i32,
    height: i32,
    /// mHz; 0 when the compositor names none.
    refresh: i32,
}

/// How a configuration request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigOutcome {
    Succeeded,
    Failed,
    Cancelled,
}

/// Event results collected by the dispatch handlers.
#[derive(Debug, Default)]
struct Events {
    /// Every bound `wl_output` with its name. The name stays empty until a `Name` event
    /// arrives (version 4), which never happens on older compositors.
    outputs: Vec<(WlOutput, String)>,
    // wlr-output-management.
    heads: Vec<HeadState>,
    modes: Vec<ModeState>,
    manager_serial: Option<u32>,
    manager_done: bool,
    config_result: Option<ConfigOutcome>,
    /// Serial of the frame object in flight. Frame objects carry the serial they were
    /// created with, and events of any other (already destroyed) frame are ignored.
    frame_serial: u64,
    /// When the compositor drew the frame, on the monotonic clock.
    drawn: Option<Duration>,
    // wlr-screencopy, per frame.
    wlr_buffer: Option<(WEnum<wl_shm::Format>, u32, u32, u32)>,
    wlr_buffer_done: bool,
    wlr_result: Option<bool>,
    wlr_y_invert: bool,
    // ext-image-copy-capture session.
    ext_size: Option<(u32, u32)>,
    /// Every shm format of the current constraint set, in the order advertised.
    ext_formats: Vec<WEnum<wl_shm::Format>>,
    /// A constraint set is being received (events seen, `done` not yet).
    ext_constraints_open: bool,
    /// Counts completed constraint sets; a frame created under an older one is stale.
    ext_generation: u64,
    ext_session_done: bool,
    ext_stopped: bool,
    // ext-image-copy-capture, per frame.
    ext_frame_result: Option<bool>,
    /// What changed since the last frame; `None` when the compositor did not say.
    ext_damage: Option<Damage>,
    ext_failure: Option<WEnum<ext_image_copy_capture_frame_v1::FailureReason>>,
}

impl Events {
    /// Resets the per-frame results for a new frame object and returns its serial.
    fn begin_frame(&mut self) -> u64 {
        self.frame_serial = self.frame_serial.wrapping_add(1);
        self.drawn = None;
        self.wlr_buffer = None;
        self.wlr_buffer_done = false;
        self.wlr_result = None;
        self.wlr_y_invert = false;
        self.ext_frame_result = None;
        self.ext_damage = None;
        self.ext_failure = None;
        self.frame_serial
    }

    /// A buffer constraint event of the ext session: the first one after a `done` starts
    /// a new set and discards the old one.
    fn open_ext_constraints(&mut self) {
        if !self.ext_constraints_open {
            self.ext_constraints_open = true;
            self.ext_session_done = false;
            self.ext_formats.clear();
        }
    }
}

/// A capture request the compositor has not answered yet. It is kept across
/// [`FrameSource::next_frame`] calls until `ready` or `failed` arrives.
#[derive(Debug)]
enum Pending {
    /// wlr-screencopy frame. `copying` is `false` while the buffer description is awaited
    /// and `true` once the copy has been requested.
    Wlr {
        frame: ZwlrScreencopyFrameV1,
        copying: bool,
    },
    /// ext-image-copy-capture frame, with the constraint generation it was created under.
    Ext {
        frame: ExtImageCopyCaptureFrameV1,
        generation: u64,
    },
}

impl Pending {
    fn destroy(self) {
        match self {
            Self::Wlr { frame, .. } => frame.destroy(),
            Self::Ext { frame, .. } => frame.destroy(),
        }
    }
}

/// A `wl_shm` buffer backed by a memfd that this process maps.
#[derive(Debug)]
struct ShmBuffer {
    ptr: NonNull<u8>,
    len: usize,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    buffer: WlBuffer,
    pool: WlShmPool,
}

impl ShmBuffer {
    fn create(
        shm: &WlShm,
        qh: &QueueHandle<Events>,
        width: u32,
        height: u32,
        stride: u32,
        format: wl_shm::Format,
    ) -> Result<Self, MediaError> {
        let len = (stride as usize)
            .checked_mul(height as usize)
            .filter(|l| *l > 0 && *l <= i32::MAX as usize)
            .ok_or_else(|| MediaError::Capture("shm buffer size out of range".into()))?;
        let fd = memfd(len)?;
        // SAFETY: `fd` is a memfd of `len` bytes that we own; the mapping is shared and
        // read-write, and it is unmapped in `Drop` before the fd can go away.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(MediaError::Io {
                what: "mapping the capture buffer",
                source: std::io::Error::last_os_error(),
            });
        }
        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| MediaError::Capture("mmap returned null".into()))?;
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            qh,
            (),
        );
        Ok(Self {
            ptr,
            len,
            width,
            height,
            stride,
            format,
            buffer,
            pool,
        })
    }

    fn matches(&self, width: u32, height: u32, stride: u32, format: wl_shm::Format) -> bool {
        self.width == width
            && self.height == height
            && self.stride == stride
            && self.format == format
    }
}

impl Pixels for ShmBuffer {
    fn bytes(&self) -> &[u8] {
        // SAFETY: `ptr` maps `len` readable bytes for as long as `self` lives (unmapped
        // only in `Drop`). The compositor writes into the buffer only while a copy into it is
        // in flight. A copy is requested only for a buffer that no frame refers to, and a
        // frame is made only after `ready`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

// SAFETY: the mapping is plain shared memory with no thread affinity, and the Wayland
// proxies may be used from any thread.
unsafe impl Send for ShmBuffer {}
// SAFETY: a shared `ShmBuffer` only gives read access to its memory; see `bytes` for the
// writes of the compositor.
unsafe impl Sync for ShmBuffer {}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        // SAFETY: the pointer and length are exactly what `mmap` returned in `create`.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
        self.buffer.destroy();
        self.pool.destroy();
    }
}

/// A buffer of the capture and what it lacks.
#[derive(Debug)]
struct PoolBuffer {
    shm: Arc<ShmBuffer>,
    /// The part that changed on the screen since this buffer was filled.
    stale: Damage,
}

/// The capture buffers, all of one size.
#[derive(Debug, Default)]
struct BufferPool {
    buffers: Vec<PoolBuffer>,
    /// The buffer of the request in flight, or of the last frame.
    target: usize,
}

impl BufferPool {
    /// A frame arrived in the target buffer; the others now lack what it brought.
    fn filled(&mut self, damage: Damage) {
        mark_filled(
            self.buffers.iter_mut().map(|b| &mut b.stale),
            self.target,
            damage,
        );
    }
}

fn memfd(len: usize) -> Result<OwnedFd, MediaError> {
    const NAME: &[u8] = b"carlink-capture\0";
    // SAFETY: `NAME` is a NUL-terminated string; memfd_create has no other preconditions.
    let raw = unsafe { libc::memfd_create(NAME.as_ptr().cast(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(MediaError::Io {
            what: "creating the capture buffer",
            source: std::io::Error::last_os_error(),
        });
    }
    // SAFETY: `raw` is a freshly created descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let size =
        libc::off_t::try_from(len).map_err(|_| MediaError::Capture("buffer too large".into()))?;
    // SAFETY: `fd` is valid and open; ftruncate only changes its size.
    if unsafe { libc::ftruncate(fd.as_raw_fd(), size) } != 0 {
        return Err(MediaError::Io {
            what: "sizing the capture buffer",
            source: std::io::Error::last_os_error(),
        });
    }
    Ok(fd)
}

fn pixel_format(format: wl_shm::Format) -> Option<PixelFormat> {
    match format {
        wl_shm::Format::Xrgb8888 => Some(PixelFormat::Xrgb8888),
        wl_shm::Format::Argb8888 => Some(PixelFormat::Argb8888),
        wl_shm::Format::Xbgr8888 => Some(PixelFormat::Xbgr8888),
        wl_shm::Format::Abgr8888 => Some(PixelFormat::Abgr8888),
        _ => None,
    }
}

fn shm_format(format: WEnum<wl_shm::Format>) -> Option<wl_shm::Format> {
    match format {
        WEnum::Value(f) => Some(f),
        WEnum::Unknown(_) => None,
    }
}

/// The first advertised shm format that this crate can convert, if any.
fn choose_shm_format(advertised: &[WEnum<wl_shm::Format>]) -> Option<wl_shm::Format> {
    advertised
        .iter()
        .copied()
        .filter_map(shm_format)
        .find(|f| pixel_format(*f).is_some())
}

/// The error for a session whose formats are all unusable; it names what was offered.
fn no_usable_format(advertised: &[WEnum<wl_shm::Format>]) -> MediaError {
    MediaError::Capture(format!(
        "ext capture session offers no supported shm format (need XRGB8888, ARGB8888, \
         XBGR8888 or ABGR8888); advertised: {advertised:?}"
    ))
}

/// Screen capture over a Wayland socket.
#[derive(Debug)]
pub struct WaylandCapture {
    conn: Connection,
    queue: EventQueue<Events>,
    qh: QueueHandle<Events>,
    events: Events,
    protocol: Protocol,
    shm: WlShm,
    output: WlOutput,
    wlr_manager: Option<ZwlrScreencopyManagerV1>,
    ext_manager: Option<ExtImageCopyCaptureManagerV1>,
    ext_session: Option<ExtImageCopyCaptureSessionV1>,
    pool: BufferPool,
    /// The next frame must bring the whole picture: there is none yet, or changes may have
    /// been lost with a request that was given up.
    want_whole: bool,
    /// The capture request in flight, if any.
    pending: Option<Pending>,
    failures: FailureRun,
}

/// A connection to the compositor whose output has the wanted mode.
struct Fitted {
    conn: Connection,
    globals: GlobalList,
    queue: EventQueue<Events>,
    events: Events,
    output: WlOutput,
}

impl Fitted {
    /// Connects to the compositor at `media.wayland_display` in `media.xdg_runtime_dir`
    /// (default `$XDG_RUNTIME_DIR`) and sets the output to `output_mode` when it differs
    /// and `wanted` still holds.
    fn connect(
        media: &MediaConfig,
        output_mode: OutputMode,
        wanted: impl Fn() -> bool,
    ) -> Result<Self, MediaError> {
        let dir: PathBuf = match &media.xdg_runtime_dir {
            Some(d) => d.clone(),
            None => std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .ok_or_else(|| MediaError::Capture("XDG_RUNTIME_DIR is not set".into()))?,
        };
        let path = dir.join(&media.wayland_display);
        let stream = UnixStream::connect(&path).map_err(|e| MediaError::Io {
            what: crate::error::CONNECTING,
            source: e,
        })?;
        let conn = Connection::from_socket(stream)
            .map_err(|e| MediaError::Capture(format!("wayland handshake: {e}")))?;
        let (globals, mut queue): (_, EventQueue<Events>) = registry_queue_init(&conn)
            .map_err(|e| MediaError::Capture(format!("registry: {e}")))?;
        let qh = queue.handle();
        let mut events = Events::default();

        let output_manager: Option<ZwlrOutputManagerV1> = globals.bind(&qh, 1..=4, ()).ok();

        // Every wl_output is bound and recorded at once. Version 4 sends `name`, which
        // fills the name in later; older compositors never do, and the first output is used.
        let wl_output_globals: Vec<(u32, u32)> = globals
            .contents()
            .clone_list()
            .iter()
            .filter(|g| g.interface == WlOutput::interface().name)
            .map(|g| (g.name, g.version))
            .collect();
        for (name, version) in wl_output_globals {
            let output: WlOutput = globals.registry().bind(name, version.min(4), &qh, ());
            tracing::info!(global = name, version, "wl_output bound");
            events.outputs.push((output, String::new()));
        }
        queue
            .roundtrip(&mut events)
            .map_err(|e| MediaError::Capture(format!("roundtrip: {e}")))?;
        let (output, picked) = super::pick_output(&events.outputs, &media.output_name)
            .cloned()
            .ok_or_else(|| MediaError::Capture("compositor has no wl_output".into()))?;
        if picked != media.output_name {
            tracing::warn!(
                wanted = %media.output_name,
                captured = %picked,
                "no output has the name in media.output_name; capturing the first one"
            );
        }
        tracing::info!(
            outputs = ?events.outputs.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(),
            "wl_output names"
        );

        if let Some(manager) = output_manager.as_ref() {
            match wait_until(&mut queue, &mut events, CONFIGURE_WAIT, |e| e.manager_done) {
                Ok(()) => configure_output(
                    &mut queue,
                    &mut events,
                    &qh,
                    manager,
                    (output_mode, &picked),
                    wanted,
                )?,
                Err(e) => tracing::error!(
                    error = %e,
                    wanted_width = output_mode.width,
                    wanted_height = output_mode.height,
                    "output heads were not reported; the output size is not set"
                ),
            }
        } else {
            tracing::warn!(
                wanted_width = output_mode.width,
                wanted_height = output_mode.height,
                "compositor has no wlr-output-management; the output size is not set"
            );
        }
        Ok(Self {
            conn,
            globals,
            queue,
            events,
            output,
        })
    }
}

/// Gives the output the mode `output_mode` without capturing it, unless `wanted` has
/// ended before that.
pub fn fit_output(
    media: &MediaConfig,
    output_mode: OutputMode,
    wanted: impl Fn() -> bool,
) -> Result<(), MediaError> {
    Fitted::connect(media, output_mode, wanted).map(drop)
}

impl WaylandCapture {
    /// Connects to the compositor, sets the output to `output_mode` when it differs, and
    /// picks the capture protocol.
    pub fn connect(media: &MediaConfig, output_mode: OutputMode) -> Result<Self, MediaError> {
        let backend = media.capture;
        let Fitted {
            conn,
            globals,
            queue,
            events,
            output,
        } = Fitted::connect(media, output_mode, || true)?;
        let qh = queue.handle();
        globals.contents().with_list(|list| {
            for g in list {
                tracing::info!(interface = %g.interface, version = g.version, "wayland global");
            }
        });

        let shm: WlShm = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| MediaError::Capture(format!("wl_shm: {e}")))?;
        let wlr_manager: Option<ZwlrScreencopyManagerV1> = globals.bind(&qh, 1..=3, ()).ok();
        let ext_manager: Option<ExtImageCopyCaptureManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        let ext_source_manager: Option<ExtOutputImageCaptureSourceManagerV1> =
            globals.bind(&qh, 1..=1, ()).ok();
        let ext_ready = ext_manager.is_some() && ext_source_manager.is_some();
        let protocol = match backend {
            CaptureBackend::ExtImageCopyCapture if ext_ready => Protocol::ExtImageCopy,
            CaptureBackend::ExtImageCopyCapture => {
                return Err(MediaError::Capture(
                    "compositor does not offer ext-image-copy-capture-v1".into(),
                ));
            }
            CaptureBackend::WlrScreencopy if wlr_manager.is_some() => Protocol::WlrScreencopy,
            CaptureBackend::WlrScreencopy => {
                return Err(MediaError::Capture(
                    "compositor does not offer wlr-screencopy-unstable-v1".into(),
                ));
            }
            _ if ext_ready => Protocol::ExtImageCopy,
            _ if wlr_manager.is_some() => Protocol::WlrScreencopy,
            _ => {
                return Err(MediaError::Capture(
                    "compositor offers no screen capture protocol".into(),
                ));
            }
        };
        tracing::info!(?protocol, "screen capture protocol selected");
        if protocol == Protocol::WlrScreencopy
            && let Some(manager) = wlr_manager.as_ref()
            && manager.version() < 2
        {
            tracing::warn!(
                version = manager.version(),
                "wlr-screencopy has no copy_with_damage; every capture copies the whole \
                 screen, also while it is static"
            );
        }

        let mut capture = Self {
            conn,
            queue,
            qh: qh.clone(),
            events,
            protocol,
            shm,
            output,
            wlr_manager,
            ext_manager,
            ext_session: None,
            pool: BufferPool::default(),
            want_whole: true,
            pending: None,
            failures: FailureRun::default(),
        };
        if protocol == Protocol::ExtImageCopy {
            let source = ext_source_manager
                .as_ref()
                .map(|m| m.create_source(&capture.output, &qh, ()))
                .ok_or_else(|| MediaError::Capture("ext source manager missing".into()))?;
            let manager = capture
                .ext_manager
                .as_ref()
                .ok_or_else(|| MediaError::Capture("ext capture manager missing".into()))?;
            let session = manager.create_session(
                &source,
                ext_image_copy_capture_manager_v1::Options::empty(),
                &qh,
                (),
            );
            capture.ext_session = Some(session);
            let deadline = Instant::now() + SESSION_WAIT;
            while !capture.events.ext_session_done {
                if Instant::now() >= deadline {
                    return Err(MediaError::Capture(
                        "ext capture session did not report its buffer".into(),
                    ));
                }
                capture.pump(Duration::from_millis(100))?;
                if capture.events.ext_stopped {
                    return Err(MediaError::Capture("ext capture session stopped".into()));
                }
            }
            tracing::info!(
                size = ?capture.events.ext_size,
                formats = ?capture.events.ext_formats,
                "ext capture session buffer constraints"
            );
            // Fail at connect, with the list, instead of on every frame.
            if choose_shm_format(&capture.events.ext_formats).is_none() {
                return Err(no_usable_format(&capture.events.ext_formats));
            }
        }
        Ok(capture)
    }

    /// Reads and dispatches Wayland events, waiting at most `timeout` for the socket.
    fn pump(&mut self, timeout: Duration) -> Result<(), MediaError> {
        self.queue
            .dispatch_pending(&mut self.events)
            .map_err(|e| MediaError::Capture(format!("dispatch: {e}")))?;
        self.conn
            .flush()
            .map_err(|e| MediaError::Capture(format!("flush: {e}")))?;
        if let Some(guard) = self.queue.prepare_read() {
            if wait_readable(guard.connection_fd().as_raw_fd(), timeout)? {
                guard
                    .read()
                    .map_err(|e| MediaError::Capture(format!("read: {e}")))?;
            } else {
                drop(guard);
            }
        }
        self.queue
            .dispatch_pending(&mut self.events)
            .map_err(|e| MediaError::Capture(format!("dispatch: {e}")))?;
        Ok(())
    }

    /// Picks the buffer for the next capture: one of this layout that no frame uses, or a
    /// new one. Buffers of another layout are given up.
    fn choose_buffer(
        &mut self,
        width: u32,
        height: u32,
        stride: u32,
        format: wl_shm::Format,
    ) -> Result<WlBuffer, MediaError> {
        let buffers = &mut self.pool.buffers;
        buffers.retain(|b| b.shm.matches(width, height, stride, format));
        if buffers.is_empty() {
            self.want_whole = true;
            tracing::info!(width, height, stride, ?format, "new capture buffers");
        }
        let free = buffers
            .iter_mut()
            .position(|b| Arc::get_mut(&mut b.shm).is_some());
        self.pool.target = match free {
            Some(free) => free,
            None => {
                // The pipeline holds two frames at most, so this stays at `BUFFERS`.
                debug_assert!(buffers.len() < BUFFERS, "a captured frame was kept");
                let shm = ShmBuffer::create(&self.shm, &self.qh, width, height, stride, format)?;
                buffers.push(PoolBuffer {
                    shm: Arc::new(shm),
                    stale: Damage::Whole,
                });
                buffers.len() - 1
            }
        };
        Ok(buffers[self.pool.target].shm.buffer.clone())
    }

    /// Destroys the request in flight, if any.
    fn drop_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.destroy();
        }
    }

    fn next_wlr(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, MediaError> {
        let manager = self
            .wlr_manager
            .clone()
            .ok_or_else(|| MediaError::Capture("screencopy manager missing".into()))?;
        let needs_done = manager.version() >= 3;
        if !matches!(self.pending, Some(Pending::Wlr { .. })) {
            self.drop_pending();
            let serial = self.events.begin_frame();
            let frame = manager.capture_output(0, &self.output, &self.qh, serial);
            self.pending = Some(Pending::Wlr {
                frame,
                copying: false,
            });
        }
        let deadline = Instant::now() + timeout;
        // Every call reads the socket at least once, also with a zero timeout, and a
        // request made in this call is flushed before the call can time out.
        let mut pumped = false;
        loop {
            if let Some(ok) = self.events.wlr_result {
                self.drop_pending();
                if !ok {
                    self.failures
                        .failed("wlr-screencopy frame failed", Instant::now())?;
                    return Ok(None);
                }
                // This protocol always copies the whole picture.
                return self
                    .finish(self.events.wlr_y_invert, Damage::Whole)
                    .map(Some);
            }
            if matches!(self.pending, Some(Pending::Wlr { copying: false, .. })) {
                let described = if needs_done {
                    self.events.wlr_buffer_done
                } else {
                    self.events.wlr_buffer.is_some()
                };
                if described {
                    self.start_wlr_copy(manager.version())?;
                    pumped = false;
                }
            }
            if pumped && Instant::now() >= deadline {
                // Nothing changed in time. The request stays in flight for the next call.
                return Ok(None);
            }
            self.pump(remaining(deadline))?;
            pumped = true;
        }
    }

    /// The compositor described the buffer it wants: creates it if needed and asks for the
    /// copy. An unusable description ends the request with an error.
    fn start_wlr_copy(&mut self, manager_version: u32) -> Result<(), MediaError> {
        let Some((fmt, w, h, stride)) = self.events.wlr_buffer else {
            self.drop_pending();
            return Err(MediaError::Capture(
                "wlr-screencopy offered no shm buffer for the output".into(),
            ));
        };
        let Some(format) = shm_format(fmt) else {
            self.drop_pending();
            return Err(MediaError::Capture(format!(
                "wlr-screencopy asks for an unknown shm format: {fmt:?}"
            )));
        };
        let buffer = match self.choose_buffer(w, h, stride, format) {
            Ok(buffer) => buffer,
            Err(e) => {
                self.drop_pending();
                return Err(e);
            }
        };
        if let Some(Pending::Wlr { frame, copying }) = self.pending.as_mut() {
            // `copy_with_damage` exists from version 2 and waits for the next change, so the
            // first picture is copied at once instead.
            if manager_version < 2 || self.want_whole {
                frame.copy(&buffer);
            } else {
                frame.copy_with_damage(&buffer);
            }
            *copying = true;
        }
        Ok(())
    }

    fn next_ext(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, MediaError> {
        let session = self
            .ext_session
            .clone()
            .ok_or_else(|| MediaError::Capture("ext capture session missing".into()))?;
        let deadline = Instant::now() + timeout;
        let mut pumped = false;
        loop {
            if self.events.ext_stopped {
                self.drop_pending();
                return Err(MediaError::Capture("ext capture session stopped".into()));
            }
            // An answer is taken first: a frame that became ready just before the
            // constraints changed is still a complete picture in our buffer.
            if self.pending.is_some()
                && let Some(ok) = self.events.ext_frame_result
            {
                self.drop_pending();
                if ok {
                    let damage = self.events.ext_damage.unwrap_or(Damage::Whole);
                    // The compositor has no y-inverted output in this path.
                    return self.finish(false, damage).map(Some);
                }
                let reason = self.events.ext_failure;
                if reason
                    == Some(WEnum::Value(
                        ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints,
                    ))
                {
                    // Expected when the output changes: the new constraints follow, and
                    // the next call captures into a buffer that fits them.
                    tracing::info!("capture buffer no longer fits the output");
                    self.want_whole = true;
                } else {
                    tracing::debug!(?reason, "ext capture frame failed");
                    self.failures
                        .failed("ext-image-copy-capture frame failed", Instant::now())?;
                }
                return Ok(None);
            }
            // A frame created under older buffer constraints cannot be used any more.
            let stale = match self.pending.as_ref() {
                Some(Pending::Ext { generation, .. }) => {
                    *generation != self.events.ext_generation || self.events.ext_constraints_open
                }
                Some(Pending::Wlr { .. }) => true,
                None => false,
            };
            if stale {
                tracing::info!("capture buffer constraints changed; requesting a new frame");
                self.drop_pending();
                // Whatever the dropped request had accumulated is asked for again in full.
                self.want_whole = true;
            }
            if self.pending.is_none() && self.events.ext_session_done {
                self.request_ext_frame(&session)?;
                pumped = false;
            }
            if pumped && Instant::now() >= deadline {
                // Nothing changed in time. The request stays in flight for the next call.
                return Ok(None);
            }
            self.pump(remaining(deadline))?;
            pumped = true;
        }
    }

    /// Creates a frame object for the current buffer constraints and asks for a capture.
    fn request_ext_frame(
        &mut self,
        session: &ExtImageCopyCaptureSessionV1,
    ) -> Result<(), MediaError> {
        let (w, h) = self
            .events
            .ext_size
            .ok_or_else(|| MediaError::Capture("ext capture session has no size".into()))?;
        let format = choose_shm_format(&self.events.ext_formats)
            .ok_or_else(|| no_usable_format(&self.events.ext_formats))?;
        let stride = w
            .checked_mul(4)
            .ok_or_else(|| MediaError::Capture("ext capture stride overflow".into()))?;
        let buffer = self.choose_buffer(w, h, stride, format)?;
        let serial = self.events.begin_frame();
        let frame: ExtImageCopyCaptureFrameV1 = session.create_frame(&self.qh, serial);
        frame.attach_buffer(&buffer);
        // The compositor adds what changes from here on; the buffer may lack more.
        let stale = if self.want_whole {
            Damage::Whole
        } else {
            self.pool.buffers[self.pool.target].stale
        };
        if let Some(r) = stale.within(w, h) {
            frame.damage_buffer(r.x as i32, r.y as i32, r.width as i32, r.height as i32);
        }
        frame.capture();
        self.pending = Some(Pending::Ext {
            frame,
            generation: self.events.ext_generation,
        });
        Ok(())
    }

    /// The frame that reported `ready`, which differs by `damage` from the one before.
    fn finish(&mut self, flip: bool, damage: Damage) -> Result<CapturedFrame, MediaError> {
        let damage = if self.want_whole {
            Damage::Whole
        } else {
            damage
        };
        let shm = self
            .pool
            .buffers
            .get(self.pool.target)
            .map(|b| b.shm.clone())
            .ok_or_else(|| MediaError::Capture("no capture buffer".into()))?;
        let format = pixel_format(shm.format).ok_or_else(|| {
            MediaError::Capture(format!("unsupported shm format {:?}", shm.format))
        })?;
        self.failures.worked();
        self.want_whole = false;
        self.pool.filled(damage);
        Ok(CapturedFrame {
            format,
            width: shm.width,
            height: shm.height,
            stride: shm.stride as usize,
            pixels: shm,
            flip,
            damage,
            drawn_at: drawn_at(self.events.drawn, monotonic(), Instant::now()),
        })
    }
}

/// The time of the monotonic clock, which the compositor's time stamps are on.
fn monotonic() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid timespec to write to; the clock always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// Dispatches events until `done` holds or `timeout` passes.
fn wait_until(
    queue: &mut EventQueue<Events>,
    events: &mut Events,
    timeout: Duration,
    done: impl Fn(&Events) -> bool,
) -> Result<(), MediaError> {
    let deadline = Instant::now() + timeout;
    while !done(events) {
        if Instant::now() >= deadline {
            return Err(MediaError::Capture(
                "the compositor did not answer in time".into(),
            ));
        }
        queue
            .roundtrip(events)
            .map_err(|e| MediaError::Capture(format!("roundtrip: {e}")))?;
        if !done(events) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}

/// Sets the head of the captured output (`output_name`; the first head when the output has no
/// name) to the requested mode, unless it has it already. The rate matters as much as the
/// size: Android and every app draw at the rate of the output. `still_wanted` is asked before
/// every try.
/// A failure is logged with both sizes and is not fatal: the mismatch warning of the
/// video worker then explains the black border.
fn configure_output(
    queue: &mut EventQueue<Events>,
    events: &mut Events,
    qh: &QueueHandle<Events>,
    manager: &ZwlrOutputManagerV1,
    (wanted, output_name): (OutputMode, &str),
    still_wanted: impl Fn() -> bool,
) -> Result<(), MediaError> {
    let Some(head) = events.heads.first().cloned() else {
        tracing::error!("no output head reported; the output stays at its current size");
        return Ok(());
    };
    let head = events
        .heads
        .iter()
        .find(|h| h.name.as_deref() == Some(output_name))
        .cloned()
        .unwrap_or(head);
    let current = head
        .current_mode
        .as_ref()
        .and_then(|m| events.modes.iter().find(|s| s.mode == *m))
        .map(|s| (s.width, s.height, s.refresh));
    let wanted_size = (wanted.width as i32, wanted.height as i32);
    if current.is_some_and(|mode| super::has_mode(mode, wanted)) {
        tracing::info!(
            width = wanted.width,
            height = wanted.height,
            fps = wanted.fps,
            "output already has the wanted mode"
        );
        return Ok(());
    }
    let name = head.name.clone().unwrap_or_default();
    let mode_mhz = i32::try_from(wanted.fps.max(1).saturating_mul(1000)).unwrap_or(60_000);
    apply_twice(still_wanted, || {
        events.config_result = None;
        let serial = events.manager_serial.unwrap_or(0);
        let config: ZwlrOutputConfigurationV1 = manager.create_configuration(serial, qh, ());
        let config_head: ZwlrOutputConfigurationHeadV1 = config.enable_head(&head.head, qh, ());
        config_head.set_custom_mode(wanted_size.0, wanted_size.1, mode_mhz);
        // The protocol forbids leaving a head out; the others are named as they are.
        for other in events.heads.iter().filter(|h| h.head != head.head) {
            if other.enabled {
                config.enable_head(&other.head, qh, ());
            } else {
                config.disable_head(&other.head);
            }
        }
        config.apply();
        let waited = wait_until(queue, events, CONFIGURE_WAIT, |e| e.config_result.is_some());
        config.destroy();
        waited?;
        match events.config_result {
            Some(ConfigOutcome::Succeeded) => {
                tracing::info!(
                    output = %name,
                    width = wanted.width,
                    height = wanted.height,
                    fps = wanted.fps,
                    "output mode set"
                );
            }
            Some(ConfigOutcome::Cancelled) => {
                // The output changed under us: take the new serial for another try.
                events.manager_done = false;
                wait_until(queue, events, CONFIGURE_WAIT, |e| e.manager_done)?;
                return Ok(ControlFlow::Continue(()));
            }
            outcome => {
                tracing::error!(
                    output = %name,
                    ?outcome,
                    actual_width = current.map_or(0, |c| c.0),
                    actual_height = current.map_or(0, |c| c.1),
                    actual_mhz = current.map_or(0, |c| c.2),
                    wanted_width = wanted.width,
                    wanted_height = wanted.height,
                    "could not set the output mode; another size does not match the encoder"
                );
            }
        }
        Ok(ControlFlow::Break(()))
    })
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// Waits until `fd` is readable or the timeout passes.
fn wait_readable(fd: std::os::fd::RawFd, timeout: Duration) -> Result<bool, MediaError> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: `pfd` is a valid, exclusively borrowed pollfd and we pass a count of one.
    let rc = unsafe { libc::poll(&raw mut pfd, 1, ms) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(MediaError::Io {
            what: "waiting for the compositor",
            source: err,
        });
    }
    Ok(rc > 0)
}

impl FrameSource for WaylandCapture {
    fn name(&self) -> &'static str {
        match self.protocol {
            Protocol::ExtImageCopy => "ext-image-copy-capture",
            Protocol::WlrScreencopy => "wlr-screencopy",
        }
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, MediaError> {
        match self.protocol {
            Protocol::WlrScreencopy => self.next_wlr(timeout),
            Protocol::ExtImageCopy => self.next_ext(timeout),
        }
    }
}

impl Drop for WaylandCapture {
    fn drop(&mut self) {
        self.drop_pending();
        if let Some(session) = self.ext_session.take() {
            session.destroy();
        }
        self.pool.buffers.clear();
        let _ = self.conn.flush();
    }
}

// --- event handlers -------------------------------------------------------------------

impl Dispatch<WlRegistry, GlobalListContents> for Events {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for Events {
    fn event(
        state: &mut Self,
        proxy: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The output was recorded when it was bound; only its name is filled in here.
        if let wl_output::Event::Name { name } = event {
            match state.outputs.iter_mut().find(|(o, _)| o == proxy) {
                Some(entry) => entry.1 = name,
                None => state.outputs.push((proxy.clone(), name)),
            }
        }
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for Events {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_manager_v1::Event::Head { head } => state.heads.push(HeadState {
                head,
                name: None,
                current_mode: None,
                enabled: false,
            }),
            zwlr_output_manager_v1::Event::Done { serial } => {
                state.manager_serial = Some(serial);
                state.manager_done = true;
            }
            _ => {}
        }
    }

    event_created_child!(Events, ZwlrOutputManagerV1, [
        0 => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for Events {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_head_v1::Event::Name { name } => {
                if let Some(h) = state.heads.iter_mut().find(|h| h.head == *proxy) {
                    h.name = Some(name);
                }
            }
            zwlr_output_head_v1::Event::Enabled { enabled } => {
                if let Some(h) = state.heads.iter_mut().find(|h| h.head == *proxy) {
                    h.enabled = enabled != 0;
                }
            }
            // The output was unplugged; its head must not appear in a configuration.
            zwlr_output_head_v1::Event::Finished => state.heads.retain(|h| h.head != *proxy),
            zwlr_output_head_v1::Event::CurrentMode { mode } => {
                if let Some(h) = state.heads.iter_mut().find(|h| h.head == *proxy) {
                    h.current_mode = Some(mode);
                }
            }
            _ => {}
        }
    }

    event_created_child!(Events, ZwlrOutputHeadV1, [
        3 => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputModeV1, ()> for Events {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputModeV1,
        event: zwlr_output_mode_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let index = match state.modes.iter().position(|m| m.mode == *proxy) {
            Some(i) => i,
            None => {
                state.modes.push(ModeState {
                    mode: proxy.clone(),
                    width: 0,
                    height: 0,
                    refresh: 0,
                });
                state.modes.len() - 1
            }
        };
        let known = &mut state.modes[index];
        match event {
            zwlr_output_mode_v1::Event::Size { width, height } => {
                (known.width, known.height) = (width, height);
            }
            zwlr_output_mode_v1::Event::Refresh { refresh } => known.refresh = refresh,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, ()> for Events {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.config_result = match event {
            zwlr_output_configuration_v1::Event::Succeeded => Some(ConfigOutcome::Succeeded),
            zwlr_output_configuration_v1::Event::Failed => Some(ConfigOutcome::Failed),
            zwlr_output_configuration_v1::Event::Cancelled => Some(ConfigOutcome::Cancelled),
            _ => state.config_result,
        };
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, u64> for Events {
    fn event(
        state: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        serial: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if *serial != state.frame_serial {
            // A frame that was already given up.
            return;
        }
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                if state.wlr_buffer.is_none() {
                    state.wlr_buffer = Some((format, width, height, stride));
                }
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => state.wlr_buffer_done = true,
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                state.wlr_y_invert = match flags {
                    WEnum::Value(f) => f.contains(zwlr_screencopy_frame_v1::Flags::YInvert),
                    WEnum::Unknown(bits) => bits & 1 != 0,
                };
            }
            zwlr_screencopy_frame_v1::Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                state.drawn = Some(wire_time(tv_sec_hi, tv_sec_lo, tv_nsec));
                state.wlr_result = Some(true);
            }
            zwlr_screencopy_frame_v1::Event::Failed => state.wlr_result = Some(false),
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for Events {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                state.open_ext_constraints();
                state.ext_size = Some((width, height));
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat { format } => {
                state.open_ext_constraints();
                state.ext_formats.push(format);
            }
            ext_image_copy_capture_session_v1::Event::Done => {
                state.ext_constraints_open = false;
                state.ext_generation = state.ext_generation.wrapping_add(1);
                state.ext_session_done = true;
            }
            ext_image_copy_capture_session_v1::Event::Stopped => state.ext_stopped = true,
            // Dmabuf constraints belong to the same set; this crate only uses shm.
            _ => state.open_ext_constraints(),
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, u64> for Events {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        serial: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if *serial != state.frame_serial {
            // A frame that was already given up.
            return;
        }
        match event {
            ext_image_copy_capture_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => state
                .ext_damage
                .get_or_insert(Damage::Nothing)
                .merge(Damage::part(x, y, width, height)),
            ext_image_copy_capture_frame_v1::Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => state.drawn = Some(wire_time(tv_sec_hi, tv_sec_lo, tv_nsec)),
            ext_image_copy_capture_frame_v1::Event::Ready => state.ext_frame_result = Some(true),
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                state.ext_failure = Some(reason);
                state.ext_frame_result = Some(false);
            }
            _ => {}
        }
    }
}

macro_rules! ignore_events {
    ($($iface:ty),* $(,)?) => {
        $(
            impl Dispatch<$iface, ()> for Events {
                fn event(
                    _: &mut Self,
                    _: &$iface,
                    _: <$iface as Proxy>::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                }
            }
        )*
    };
}

ignore_events!(
    WlShm,
    WlShmPool,
    WlBuffer,
    ZwlrScreencopyManagerV1,
    ExtImageCopyCaptureManagerV1,
    ExtOutputImageCaptureSourceManagerV1,
    ExtImageCaptureSourceV1,
    ZwlrOutputConfigurationHeadV1,
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_formats_map_to_pixel_formats() {
        assert_eq!(
            pixel_format(wl_shm::Format::Xrgb8888),
            Some(PixelFormat::Xrgb8888)
        );
        assert_eq!(
            pixel_format(wl_shm::Format::Abgr8888),
            Some(PixelFormat::Abgr8888)
        );
        assert_eq!(pixel_format(wl_shm::Format::Nv12), None);
    }

    #[test]
    fn unknown_enum_values_are_rejected() {
        assert_eq!(shm_format(WEnum::Unknown(0x1234)), None);
        assert_eq!(
            shm_format(WEnum::Value(wl_shm::Format::Argb8888)),
            Some(wl_shm::Format::Argb8888)
        );
    }

    #[test]
    fn the_first_convertible_shm_format_is_chosen() {
        let advertised = [
            WEnum::Unknown(0x3231_564e),
            WEnum::Value(wl_shm::Format::Nv12),
            WEnum::Value(wl_shm::Format::Xbgr8888),
            WEnum::Value(wl_shm::Format::Xrgb8888),
        ];
        assert_eq!(
            choose_shm_format(&advertised),
            Some(wl_shm::Format::Xbgr8888)
        );
        assert_eq!(choose_shm_format(&advertised[..2]), None);
        assert_eq!(choose_shm_format(&[]), None);
        let message = no_usable_format(&advertised[..2]).to_string();
        assert!(message.contains("Nv12"), "{message}");
    }

    #[test]
    fn a_new_constraint_set_replaces_the_old_formats() {
        let mut events = Events::default();
        events.open_ext_constraints();
        events.ext_formats.push(WEnum::Value(wl_shm::Format::Nv12));
        events.open_ext_constraints();
        events
            .ext_formats
            .push(WEnum::Value(wl_shm::Format::Argb8888));
        assert_eq!(events.ext_formats.len(), 2, "one set until `done`");
        // `done` closes the set; the next constraint event starts a new one.
        events.ext_constraints_open = false;
        events.ext_session_done = true;
        events.open_ext_constraints();
        assert!(events.ext_formats.is_empty());
        assert!(!events.ext_session_done);
    }

    #[test]
    fn a_new_frame_resets_the_per_frame_results() {
        let mut events = Events {
            wlr_result: Some(true),
            wlr_buffer_done: true,
            wlr_y_invert: true,
            ext_frame_result: Some(false),
            ext_damage: Some(Damage::Whole),
            drawn: Some(Duration::ZERO),
            ..Events::default()
        };
        let first = events.begin_frame();
        assert_eq!(events.wlr_result, None);
        assert!(!events.wlr_buffer_done && !events.wlr_y_invert);
        assert_eq!(events.ext_frame_result, None);
        assert_eq!(events.ext_damage, None);
        assert_eq!(events.drawn, None);
        assert_ne!(events.begin_frame(), first);
    }

    #[test]
    fn zero_timeout_poll_does_not_block() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(!wait_readable(a.as_raw_fd(), Duration::ZERO).unwrap());
    }
}
