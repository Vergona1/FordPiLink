//! Power-cut-safe file writes.
//!
//! The car removes power without warning on every drive, so every persistent
//! file is written as: temp file in the same directory, flush + fsync, rename
//! over the target. A reader sees either the old or the new content.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::CoreError;

fn io_err(path: &Path, source: std::io::Error) -> CoreError {
    CoreError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// One fixed name per file, so that a temp file left by a power cut is used up
/// by the next write and they do not pile up.
fn temp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

/// Atomically replaces `path` with `data`. Creates parent directories.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<(), CoreError> {
    write_atomic_impl(path, data, false)
}

/// Like [`write_atomic`], but the file is created owner-only (mode 0600 on Unix).
/// Use it for token stores and anything else that must not be world readable.
pub fn write_atomic_private(path: &Path, data: &[u8]) -> Result<(), CoreError> {
    write_atomic_impl(path, data, true)
}

fn write_atomic_impl(path: &Path, data: &[u8], private: bool) -> Result<(), CoreError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
    }
    let tmp = temp_path(path);
    let result = (|| -> std::io::Result<()> {
        // A leftover keeps its old mode when it is opened again.
        let _ = fs::remove_file(&tmp);
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut file = opts.open(&tmp)?;
        file.write_all(data)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        // An empty directory in the file's place would block it for ever. One
        // with content is somebody's data (or a wrong path) and stays.
        if fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
            let _ = fs::remove_dir(path);
        }
        fs::rename(&tmp, path)?;
        // Persist the rename itself. Directory fsync is not available on Windows.
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            let dir = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            if let Ok(d) = fs::File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(io_err(path, e));
    }
    Ok(())
}

/// Removes a file and what a cut-off write may have left beside it.
pub fn remove(path: &Path) -> Result<(), CoreError> {
    for path in [path, &temp_path(path)] {
        match fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io_err(path, e)),
            _ => {}
        }
    }
    Ok(())
}

/// Reads a file, returning `Ok(None)` when it does not exist.
pub fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, CoreError> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err(path, e)),
    }
}

/// Writes everything of the file system that `folder` is on to the card: also what other
/// programs have written. Blocks until it is there, which can take a second.
pub fn write_out(folder: &Path) -> Result<(), CoreError> {
    #[cfg(target_os = "linux")]
    let done = fs::File::open(folder).and_then(|f| Ok(rustix::fs::syncfs(&f)?));
    // Only the Pi loses its power.
    #[cfg(not(target_os = "linux"))]
    let done = fs::metadata(folder).map(|_| ());
    done.map_err(|e| io_err(folder, e))
}

/// `true` when the last write to this file was cut off in the middle of a line.
fn ends_inside_a_line(file: &mut fs::File) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let mut last = [b'\n'];
    let read = file
        .seek(SeekFrom::End(-1))
        .and_then(|_| file.read_exact(&mut last));
    read.is_ok() && last[0] != b'\n'
}

/// Appends one line and fsyncs it. Used by the probe and first-contact logs,
/// whose last line before a brown-out is the one that matters. A line that a power cut
/// left unfinished is ended first, so that it does not swallow this one.
pub fn append_line_synced(path: &Path, line: &str) -> Result<(), CoreError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)
        .map_err(|e| io_err(path, e))?;
    let mut buf = Vec::with_capacity(line.len() + 2);
    if ends_inside_a_line(&mut file) {
        buf.push(b'\n');
    }
    buf.extend_from_slice(line.trim_end_matches(['\r', '\n']).as_bytes());
    buf.push(b'\n');
    file.write_all(&buf).map_err(|e| io_err(path, e))?;
    file.sync_data().map_err(|e| io_err(path, e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("state.json");
        write_atomic(&path, b"one").unwrap();
        write_atomic_private(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["state.json".to_string()]);
    }

    #[test]
    fn a_leftover_temp_file_is_used_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::write(temp_path(&path), b"cut off").unwrap();
        write_atomic_private(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_removed_file_leaves_no_temp_either() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        remove(&path).unwrap();
        fs::write(&path, b"old").unwrap();
        fs::write(temp_path(&path), b"cut off").unwrap();
        remove(&path).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn an_empty_directory_in_place_of_the_file_goes_a_full_one_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::create_dir(&path).unwrap();
        assert!(read_optional(&path).is_err());
        write_atomic(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");

        let full = dir.path().join("full");
        fs::create_dir(&full).unwrap();
        fs::write(full.join("keep"), b"x").unwrap();
        assert!(write_atomic(&full, b"new").is_err());
        assert!(full.join("keep").exists());
        assert!(!temp_path(&full).exists());
    }

    #[test]
    fn read_optional_distinguishes_missing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_optional(&dir.path().join("nope")).unwrap().is_none());
        let p = dir.path().join("yes");
        write_atomic(&p, b"x").unwrap();
        assert_eq!(read_optional(&p).unwrap().unwrap(), b"x");
    }

    #[test]
    fn append_line_adds_exactly_one_newline() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("log").join("probe.log");
        append_line_synced(&p, "a").unwrap();
        append_line_synced(&p, "b\r\n").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "a\nb\n");
        fs::write(&p, "a\ncut o").unwrap();
        append_line_synced(&p, "b").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "a\ncut o\nb\n");
    }

    #[test]
    fn the_whole_file_system_is_written_out() {
        let dir = tempfile::tempdir().unwrap();
        write_out(dir.path()).unwrap();
        assert!(write_out(&dir.path().join("none")).is_err());
    }
}
