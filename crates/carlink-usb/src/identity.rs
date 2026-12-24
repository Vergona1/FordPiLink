//! USB serial number: generation in the configured shape, validation of a
//! pinned value and persistence so the car sees one stable "phone" (spec 01
//! section 1.2).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use carlink_core::config::SerialFormat;

use crate::UsbError;

/// Hex digits of a generated serial.
const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Serials that could not be written (read-only or full disk), by file. The
/// gadget is presented anyway, and as the same phone for the whole run.
static UNSAVED: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

fn unsaved() -> MutexGuard<'static, Vec<(PathBuf, String)>> {
    UNSAVED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Serial shapes that can be produced. Lengths: `Hex40` 40 characters,
/// `Modern24` 24 characters (`00008030` followed by 16 hex digits: the UDID of
/// a modern iPhone without its dash, spec 01 section 1.2), `Short17` 17
/// characters.
pub fn generate_with(
    format: SerialFormat,
    random: &mut impl FnMut(&mut [u8]) -> Result<(), UsbError>,
) -> Result<String, UsbError> {
    match format {
        SerialFormat::Hex40 => hex_upper_from(40, random),
        SerialFormat::Short17 => hex_upper_from(17, random),
        SerialFormat::Modern24 => {
            let tail = hex_upper_from(16, random)?;
            Ok(format!("00008030{tail}"))
        }
    }
}

fn hex_upper_from(
    len: usize,
    random: &mut impl FnMut(&mut [u8]) -> Result<(), UsbError>,
) -> Result<String, UsbError> {
    let mut raw = vec![0u8; len.div_ceil(2)];
    random(&mut raw)?;
    let mut out = String::with_capacity(len);
    for b in raw {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out.truncate(len);
    Ok(out)
}

/// Generates a serial from the operating system's random source.
pub fn generate(format: SerialFormat) -> Result<String, UsbError> {
    generate_with(format, &mut os_random)
}

/// Fills `buf` from the OS random source.
#[cfg(unix)]
pub fn os_random(buf: &mut [u8]) -> Result<(), UsbError> {
    use std::io::Read;
    let mut f = std::fs::File::open("/dev/urandom").map_err(|e| UsbError::Io {
        what: "open /dev/urandom".into(),
        source: e,
    })?;
    f.read_exact(buf).map_err(|e| UsbError::Io {
        what: "read /dev/urandom".into(),
        source: e,
    })
}

/// Random bytes are only needed on the Pi; elsewhere the serial must be pinned.
#[cfg(not(unix))]
pub fn os_random(_buf: &mut [u8]) -> Result<(), UsbError> {
    Err(UsbError::Unsupported)
}

/// `true` when a serial is usable as a USB string: 1 to 40 printable ASCII
/// characters without spaces.
pub fn is_valid_serial(s: &str) -> bool {
    !s.is_empty() && s.len() <= 40 && s.bytes().all(|b| b.is_ascii_graphic())
}

/// [`load_or_create_with`] using the OS random source.
pub fn load_or_create(
    pinned: Option<&str>,
    format: SerialFormat,
    path: &Path,
) -> Result<String, UsbError> {
    load_or_create_with(pinned, format, path, &mut os_random)
}

/// The serial the car sees: the pinned one, else the kept one. `None` when no
/// gadget was ever presented. Reads a file.
pub fn presented(pinned: Option<&str>, path: &Path) -> Option<String> {
    match pinned {
        Some(p) => Some(p.to_owned()).filter(|p| is_valid_serial(p)),
        None => kept(path),
    }
}

fn kept(path: &Path) -> Option<String> {
    let unsaved = unsaved()
        .iter()
        .find(|(file, _)| file == path)
        .map(|(_, serial)| serial.clone());
    unsaved.or_else(|| {
        carlink_core::fsutil::read_optional(path)
            .ok()
            .flatten()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .map(|text| text.trim().to_owned())
            .filter(|t| is_valid_serial(t))
    })
}

/// Returns the persisted serial, or generates and persists one. A pinned value
/// wins over the file. An unreadable or invalid file is replaced; when that
/// fails too, the serial lasts until the process ends.
pub fn load_or_create_with(
    pinned: Option<&str>,
    format: SerialFormat,
    path: &Path,
    random: &mut impl FnMut(&mut [u8]) -> Result<(), UsbError>,
) -> Result<String, UsbError> {
    if let Some(p) = pinned {
        if is_valid_serial(p) {
            return Ok(p.to_owned());
        }
        return Err(UsbError::Config(format!(
            "pinned USB serial {p:?} is not valid"
        )));
    }
    if let Some(serial) = kept(path) {
        return Ok(serial);
    }
    let fresh = generate_with(format, random)?;
    write_serial(path, &fresh);
    Ok(fresh)
}

/// Replaces the persisted serial (the opt-in rotation of spec 01 section 1.2).
pub fn rotate_with(
    format: SerialFormat,
    path: &Path,
    random: &mut impl FnMut(&mut [u8]) -> Result<(), UsbError>,
) -> Result<String, UsbError> {
    let fresh = generate_with(format, random)?;
    write_serial(path, &fresh);
    Ok(fresh)
}

fn write_serial(path: &Path, serial: &str) {
    let written = carlink_core::fsutil::write_atomic(path, format!("{serial}\n").as_bytes());
    let mut unsaved = unsaved();
    unsaved.retain(|(file, _)| file != path);
    if let Err(e) = written {
        tracing::warn!(
            "usb: the serial is not saved, the car sees a new phone after a restart: {e}"
        );
        unsaved.push((path.to_path_buf(), serial.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counting_random() -> impl FnMut(&mut [u8]) -> Result<(), UsbError> {
        let mut n = 0u8;
        move |buf: &mut [u8]| {
            for b in buf.iter_mut() {
                *b = n;
                n = n.wrapping_add(0x5B);
            }
            Ok(())
        }
    }

    #[test]
    fn hex40_has_40_uppercase_hex_digits() {
        let s = generate_with(SerialFormat::Hex40, &mut counting_random()).unwrap();
        assert_eq!(s.len(), 40);
        assert!(
            s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
        );
    }

    #[test]
    fn modern24_shape() {
        let s = generate_with(SerialFormat::Modern24, &mut counting_random()).unwrap();
        assert_eq!(s.len(), 24);
        assert!(s.starts_with("00008030"));
        assert!(!s.contains('-'));
        assert!(
            s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
        );
    }

    #[test]
    fn short17_length() {
        let s = generate_with(SerialFormat::Short17, &mut counting_random()).unwrap();
        assert_eq!(s.len(), 17);
    }

    #[test]
    fn validation() {
        assert!(is_valid_serial("00112233445566778899AABBCCDDEEFF00112233"));
        assert!(!is_valid_serial(""));
        assert!(!is_valid_serial("has space"));
        assert!(!is_valid_serial(&"A".repeat(41)));
    }

    #[test]
    fn pinned_serial_wins_and_invalid_pin_is_config_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usb_serial");
        let s = load_or_create(Some("ABC123"), SerialFormat::Hex40, &path).unwrap();
        assert_eq!(s, "ABC123");
        assert!(!path.exists());
        assert!(matches!(
            load_or_create(Some("bad pin"), SerialFormat::Hex40, &path),
            Err(UsbError::Config(_))
        ));
    }

    #[test]
    fn a_disk_that_takes_no_file_still_gives_one_stable_serial() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        let path = blocker.join("usb_serial");
        let mut rnd = counting_random();
        let first = load_or_create_with(None, SerialFormat::Short17, &path, &mut rnd).unwrap();
        let again = load_or_create_with(None, SerialFormat::Short17, &path, &mut rnd).unwrap();
        assert_eq!(first, again);
        let rotated = rotate_with(SerialFormat::Short17, &path, &mut rnd).unwrap();
        assert_ne!(rotated, first);
        let after = load_or_create_with(None, SerialFormat::Short17, &path, &mut rnd).unwrap();
        assert_eq!(after, rotated);
    }

    #[test]
    fn a_damaged_serial_file_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usb_serial");
        let mut rnd = counting_random();
        for junk in [&b""[..], &[0; 64], &[0xff, 0xfe]] {
            std::fs::write(&path, junk).unwrap();
            let made = load_or_create_with(None, SerialFormat::Short17, &path, &mut rnd).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), made);
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let made = load_or_create_with(None, SerialFormat::Short17, &path, &mut rnd).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), made);
    }

    #[test]
    fn persisted_serial_is_reused_and_invalid_file_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usb_serial");
        std::fs::write(&path, "   \n").unwrap();
        let mut rnd = counting_random();
        let first = load_or_create_with(None, SerialFormat::Short17, &path, &mut rnd).unwrap();
        assert_eq!(first.len(), 17);
        let again = load_or_create_with(None, SerialFormat::Short17, &path, &mut rnd).unwrap();
        assert_eq!(first, again);
        let rotated = rotate_with(SerialFormat::Short17, &path, &mut rnd).unwrap();
        assert_ne!(rotated, first);
    }

    #[test]
    fn the_presented_serial_is_the_pinned_or_the_stored_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial");
        assert_eq!(presented(None, &path), None, "nothing is made up");
        assert!(!path.exists());
        std::fs::write(&path, "ABC123\n").unwrap();
        assert_eq!(presented(None, &path).as_deref(), Some("ABC123"));
        assert_eq!(presented(Some("PIN"), &path).as_deref(), Some("PIN"));
    }
}
