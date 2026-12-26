//! Saves and removes Wi-Fi networks for the daemon, and nothing else of
//! NetworkManager.
//!
//! The right to change profiles (`settings.modify.system`) is also the right to read
//! every saved password and to change every other connection. So the user `carlink`
//! does not have it: only these two steps run as root, and neither of them ever says
//! a password or a name, not in an error either.

use std::fs::OpenOptions;
use std::io::{Read, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use carlink_core::wifi::{MAX_NAME_BYTES, NewWifi, WifiKey, WifiLock, WifiPassword};
use uuid::Uuid;

/// Where NetworkManager keeps its profiles. Only root can read them.
const PROFILES: &str = "/etc/NetworkManager/system-connections";
/// `nmcli` below `timeout`: a NetworkManager that hangs must not hold the daemon up.
const TIMEOUT: &str = "/usr/bin/timeout";
const NMCLI: [&str; 4] = ["10", "/usr/bin/nmcli", "--wait", "8"];
/// What `nmcli` answers for a connection that does not exist.
const NOT_THERE: i32 = 10;
/// Longest network that is read, bytes.
const MAX_INPUT: u64 = 2048;

/// `wifi-add`: saves the network that stands on stdin.
pub fn add(input: impl Read) -> Result<String> {
    let new = read(input)?;
    let path = Path::new(PROFILES).join(format!("{}.nmconnection", new.id));
    write(&path, &keyfile(&new))?;
    let path = path.to_str().context("the path is not text")?;
    if nmcli(&["connection", "load", path])?.0 != Some(0) {
        let _ = std::fs::remove_file(path);
        bail!("NetworkManager did not take the network");
    }
    Ok("saved\n".to_owned())
}

/// `wifi-forget <uuid>`: removes one Wi-Fi network, and no other kind of connection.
pub fn forget(id: &str) -> Result<String> {
    let id = checked_id(id)?;
    let fields = "connection.type,802-11-wireless.mode";
    match nmcli(&["-g", fields, "connection", "show", "uuid", &id])? {
        (Some(NOT_THERE), _) => return Ok("absent\n".to_owned()),
        (Some(0), kind) if is_network(&kind) => {}
        (Some(0), _) => bail!("this is no Wi-Fi network"),
        _ => bail!("NetworkManager did not answer"),
    }
    match nmcli(&["connection", "delete", "uuid", &id])?.0 {
        Some(0) => Ok("forgotten\n".to_owned()),
        Some(NOT_THERE) => Ok("absent\n".to_owned()),
        _ => bail!("NetworkManager did not remove the network"),
    }
}

/// Its status and what it printed. What it says about errors can hold names, so that
/// is not looked at.
fn nmcli(args: &[&str]) -> Result<(Option<i32>, String)> {
    let out = Command::new(TIMEOUT)
        .args(NMCLI)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .context("could not start nmcli")?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    Ok((out.status.code(), text))
}

/// A Wi-Fi that is joined, not a hotspot of our own.
fn is_network(shown: &str) -> bool {
    let mut lines = shown.lines().map(str::trim);
    lines.next() == Some("802-11-wireless")
        && matches!(lines.next(), None | Some("" | "infrastructure"))
}

/// Only the usual way to write it: it becomes the name of a file.
fn checked_id(id: &str) -> Result<String> {
    let uuid = Uuid::try_parse(id).ok();
    let usual = uuid.map(|u| u.hyphenated().to_string());
    usual.filter(|u| u == id).context("this is no UUID")
}

fn read(input: impl Read) -> Result<NewWifi> {
    let mut text = String::new();
    let read = input.take(MAX_INPUT).read_to_string(&mut text);
    // Wiped when it goes.
    let text = WifiPassword::new(text);
    read.context("could not read the network")?;
    // The words of serde could repeat a part of it.
    let new: NewWifi =
        serde_json::from_str(text.expose()).map_err(|_| anyhow::anyhow!("this is no network"))?;
    checked_id(&new.id)?;
    ensure!(
        (1..=MAX_NAME_BYTES).contains(&new.ssid.len()) && new.name.len() <= MAX_NAME_BYTES * 3,
        "the name has a wrong length"
    );
    let fits = match new.key.lock() {
        WifiLock::Open => new.password.is_none(),
        WifiLock::Password => new.password.as_ref().is_some_and(WifiPassword::is_possible),
        WifiLock::Unsupported => false,
    };
    ensure!(fits, "the password does not fit the network");
    Ok(new)
}

/// A value as a key file wants it: one line, and no space gets lost at its ends.
fn escaped(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 2);
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            c if c == ' ' || c.is_control() => out.push_str("\\s"),
            c => out.push(c),
        }
    }
    out
}

/// The profile as NetworkManager keeps it.
fn keyfile(new: &NewWifi) -> WifiPassword {
    let ssid: String = new.ssid.iter().map(|b| format!("{b};")).collect();
    let mut text = format!(
        "[connection]\nid={}\nuuid={}\ntype=wifi\nautoconnect=true\n\n\
         [wifi]\nmode=infrastructure\nssid={ssid}\nhidden={}\npowersave=2\n\n\
         [ipv4]\nmethod=auto\n\n[ipv6]\nmethod=auto\n",
        escaped(&new.name),
        new.id,
        new.hidden,
    );
    // It does not grow after this: that would leave a copy behind that nobody wipes.
    text.reserve(256);
    let management = match new.key {
        WifiKey::Psk => "wpa-psk",
        WifiKey::Sae => "sae",
        WifiKey::Owe => "owe",
        WifiKey::Open | WifiKey::Unsupported => return WifiPassword::new(text),
    };
    text.push_str("\n[wifi-security]\nkey-mgmt=");
    text.push_str(management);
    if let Some(password) = &new.password {
        let psk = WifiPassword::new(escaped(password.expose()));
        text.push_str("\npsk=");
        text.push_str(psk.expose());
    }
    text.push('\n');
    WifiPassword::new(text)
}

/// Written beside it and renamed: a power cut leaves a whole profile or none. The name
/// of the first one does not end as NetworkManager wants it.
fn write(path: &Path, text: &WifiPassword) -> Result<()> {
    let aside = path.with_extension("new");
    let _ = std::fs::remove_file(&aside);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let done = options
        .open(&aside)
        .and_then(|mut file| {
            file.write_all(text.expose().as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&aside, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&aside);
    }
    done.context("could not save the network")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0a1b2c3d-0000-4000-8000-000000000001";

    fn new(key: WifiKey, password: Option<&str>) -> NewWifi {
        NewWifi {
            id: ID.into(),
            name: "Truck".into(),
            ssid: b"Truck".to_vec(),
            key,
            hidden: false,
            password: password.map(WifiPassword::new),
        }
    }

    fn sent(new: &NewWifi) -> Result<NewWifi> {
        read(serde_json::to_vec(new).unwrap().as_slice())
    }

    #[test]
    fn a_profile_has_the_right_lock_and_saves_no_power() {
        for (key, password, management) in [
            (WifiKey::Psk, Some("12345678"), Some("wpa-psk")),
            (WifiKey::Sae, Some("12345678"), Some("sae")),
            (WifiKey::Owe, None, Some("owe")),
            (WifiKey::Open, None, None),
        ] {
            let new = new(key, password);
            assert_eq!(sent(&new).unwrap(), new);
            let file = keyfile(&new);
            let lines: Vec<_> = file.expose().lines().collect();
            for line in ["type=wifi", "ssid=84;114;117;99;107;", "powersave=2"] {
                assert!(lines.contains(&line), "{line}");
            }
            let found = lines.iter().find_map(|l| l.strip_prefix("key-mgmt="));
            assert_eq!(found, management);
            assert_eq!(lines.contains(&"psk=12345678"), password.is_some());
        }
    }

    #[test]
    fn no_name_and_no_password_makes_a_line_of_its_own() {
        let mut new = new(WifiKey::Psk, Some(" a\\b;#=[x] "));
        new.name = "x\npermissions=user:me\r[vpn]".into();
        let file = keyfile(&new);
        let lines: Vec<_> = file.expose().lines().collect();
        assert!(lines.contains(&"psk=\\sa\\\\b;#=[x]\\s"));
        assert!(lines.contains(&"id=x\\spermissions=user:me\\s[vpn]"));
        assert_eq!(lines.iter().filter(|l| l.starts_with('[')).count(), 5);
    }

    #[test]
    fn what_does_not_fit_is_refused_without_repeating_it() {
        let good = new(WifiKey::Psk, Some("12345678"));
        let change = |f: fn(&mut NewWifi)| {
            let mut bad = good.clone();
            f(&mut bad);
            bad
        };
        for bad in [
            change(|n| n.id = "../../shadow".into()),
            change(|n| n.id = ID.to_uppercase()),
            change(|n| n.ssid = Vec::new()),
            change(|n| n.ssid = vec![b'x'; 33]),
            change(|n| n.name = "n".repeat(97)),
            change(|n| n.password = None),
            change(|n| n.password = Some(WifiPassword::new("s3cret\nlines"))),
            change(|n| n.key = WifiKey::Open),
            change(|n| n.key = WifiKey::Unsupported),
        ] {
            let error = format!("{:#}", sent(&bad).unwrap_err());
            assert!(!error.contains("s3cret") && !error.contains("Truck"));
        }
        let error = read(&b"{\"password\":\"s3cret pass\""[..]).unwrap_err();
        assert!(!format!("{error:#}").contains("s3cret"));
        assert!(read(std::io::repeat(b' ')).is_err());
    }

    #[test]
    fn only_a_wifi_network_can_be_forgotten() {
        assert!(is_network("802-11-wireless\ninfrastructure\n"));
        assert!(is_network("802-11-wireless\n\n"));
        for other in ["802-3-ethernet\n\n", "vpn\n", "", "802-11-wireless\nap\n"] {
            assert!(!is_network(other), "{other}");
        }
        for bad in ["", "all", "--help", "0a1b2c3d000040008000000000000001"] {
            assert!(forget(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_profile_is_written_whole_and_leaves_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{ID}.nmconnection"));
        let file = keyfile(&new(WifiKey::Psk, Some("12345678")));
        write(&path, &file).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), file.expose());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
