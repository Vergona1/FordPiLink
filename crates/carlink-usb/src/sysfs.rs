//! Small sysfs / configfs helpers: read-trim, write-and-verify, directory
//! listing. Every write that matters is followed by a read-back by its caller.

use std::fs;
use std::path::Path;

use crate::UsbError;

/// Wraps an I/O error with the operation that failed.
pub fn io_err(what: impl Into<String>, source: std::io::Error) -> UsbError {
    UsbError::Io {
        what: what.into(),
        source,
    }
}

/// Runs `work` on a blocking thread, so the async runtime does not wait on the
/// kernel.
pub async fn blocking<T, F>(what: &'static str, work: F) -> Result<T, UsbError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| UsbError::Kernel(format!("{what} thread: {e}")))
}

/// Reads a sysfs attribute, trimmed of surrounding whitespace and newline.
pub fn read_trim(path: &Path) -> Result<String, UsbError> {
    fs::read_to_string(path)
        .map(|s| s.trim().to_owned())
        .map_err(|e| io_err(format!("read {}", path.display()), e))
}

/// Reads a sysfs attribute, `None` when it does not exist.
pub fn read_optional(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

/// Writes a sysfs attribute (no newline appended: sysfs expects the bare value).
pub fn write_attr(path: &Path, value: &str) -> Result<(), UsbError> {
    fs::write(path, value.as_bytes())
        .map_err(|e| io_err(format!("write {} = {value:?}", path.display()), e))
}

/// Entry names of a directory, sorted. Empty when the directory is missing.
pub fn list_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = match fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

/// `mkdir` that accepts an existing directory.
pub fn mkdir_p(path: &Path) -> Result<(), UsbError> {
    fs::create_dir_all(path).map_err(|e| io_err(format!("mkdir {}", path.display()), e))
}

/// Parses a sysfs hex value such as `12a8` or `0x12a8`.
pub fn parse_hex_u16(text: &str) -> Option<u16> {
    let t = text.trim();
    let t = t.strip_prefix("0x").unwrap_or(t);
    u16::from_str_radix(t, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_parsing_accepts_both_forms() {
        assert_eq!(parse_hex_u16("12a8\n"), Some(0x12A8));
        assert_eq!(parse_hex_u16("0x05ac"), Some(0x05AC));
        assert_eq!(parse_hex_u16("zz"), None);
    }

    #[test]
    fn write_attr_then_read_back_matches_on_a_plain_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("role");
        write_attr(&p, "host").unwrap();
        assert_eq!(read_trim(&p).unwrap(), "host");
    }

    #[test]
    fn missing_directory_lists_empty() {
        assert!(list_names(Path::new("/definitely/not/here/carlink")).is_empty());
    }
}
