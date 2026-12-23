//! Writes the car's NMEA sentences into a named pipe for gpsd.
//!
//! gpsd is started with this FIFO as a device (`gpsd /run/carlink/nmea`).
//! The writer opens the FIFO non-blocking: with no reader gpsd is not running,
//! the open fails with `ENXIO`, lines are discarded and the open is retried every
//! two seconds. A full pipe drops the line (counted in the log) rather than
//! stalling the vehicle hub. Sentences are short (well under `PIPE_BUF`), so a
//! write is atomic.

use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::time::Duration;

use carlink_core::shutdown::Shutdown;
use rustix::fs::{CWD, FileType, Mode, OFlags};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::VehicleError;

const RETRY: Duration = Duration::from_secs(2);

/// Mode of the FIFO. Set with `chmod` after creation so the umask does not
/// matter; gpsd's user needs read access.
const FIFO_MODE: u32 = 0o664;

/// Creates the FIFO if it is missing (the parent directory too). An existing path
/// that is not a FIFO is refused: writing into it would grow a file in RAM.
pub fn ensure_fifo(path: &Path) -> Result<(), VehicleError> {
    if let Ok(meta) = std::fs::metadata(path) {
        return if meta.file_type().is_fifo() {
            Ok(())
        } else {
            Err(VehicleError::Config(format!(
                "{} exists and is not a FIFO",
                path.display()
            )))
        };
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| VehicleError::Io {
            context: format!("create {}", parent.display()),
            source: e,
        })?;
    }
    rustix::fs::mknodat(CWD, path, FileType::Fifo, Mode::from_raw_mode(FIFO_MODE), 0).map_err(
        |e| VehicleError::Io {
            context: format!("mkfifo {}", path.display()),
            source: io::Error::from(e),
        },
    )?;
    rustix::fs::chmod(path, Mode::from_raw_mode(FIFO_MODE)).map_err(|e| VehicleError::Io {
        context: format!("chmod {}", path.display()),
        source: io::Error::from(e),
    })
}

/// The error of a path that is not a FIFO at open time. [`run`] stops on it.
fn not_a_fifo() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "NMEA path is not a FIFO")
}

fn open_writer(path: &Path) -> io::Result<File> {
    let fd = rustix::fs::open(
        path,
        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let file = File::from(fd);
    if !file.metadata()?.file_type().is_fifo() {
        return Err(not_a_fifo());
    }
    Ok(file)
}

/// Runs until shutdown or until the sender side is dropped.
pub async fn run(
    path: std::path::PathBuf,
    mut lines: mpsc::Receiver<String>,
    mut shutdown: Shutdown,
) {
    if let Err(e) = ensure_fifo(&path) {
        warn!("NMEA FIFO unavailable: {e}; car location will not reach gpsd");
        return;
    }
    let mut dropped: u64 = 0;
    loop {
        if shutdown.is_triggered() {
            return;
        }
        match open_writer(&path) {
            Err(e) if e.kind() == ErrorKind::InvalidData => {
                warn!(
                    "NMEA path {} was replaced by a non-FIFO; stopping the car NMEA feed",
                    path.display()
                );
                return;
            }
            Ok(mut file) => {
                info!("NMEA FIFO {} has a reader", path.display());
                loop {
                    tokio::select! {
                        _ = shutdown.wait() => return,
                        line = lines.recv() => {
                            let Some(line) = line else { return };
                            match write_line(&mut file, &line) {
                                Ok(()) => {}
                                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                    dropped += 1;
                                    if dropped.is_power_of_two() {
                                        debug!(dropped, "NMEA FIFO full; sentences dropped");
                                    }
                                }
                                Err(e) => {
                                    info!("NMEA FIFO reader went away ({e}); waiting for gpsd");
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => debug!("NMEA FIFO not open for reading yet: {e}"),
        }
        // Discard what arrives while nobody reads, then retry the open.
        tokio::select! {
            _ = shutdown.wait() => return,
            _ = tokio::time::sleep(RETRY) => {}
        }
        while lines.try_recv().is_ok() {}
    }
}

fn write_line(file: &mut File, line: &str) -> io::Result<()> {
    let mut buf = String::with_capacity(line.len() + 1);
    buf.push_str(line);
    buf.push('\n');
    file.write_all(buf.as_bytes())
}
