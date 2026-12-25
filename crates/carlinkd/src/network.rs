//! Wi-Fi name and internet state for the Settings screen, from NetworkManager.

use std::time::Duration;

/// What the Settings screen shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub ssid: Option<String>,
    /// `None` when nobody could tell.
    pub online: Option<bool>,
}

/// Asks `nmcli`. Everything is unknown where there is none.
pub async fn status() -> Status {
    if !cfg!(target_os = "linux") {
        return Status::default();
    }
    let (wifi, connectivity) = tokio::join!(
        nmcli(&[
            "-t",
            "-f",
            "ACTIVE,SSID",
            "device",
            "wifi",
            "list",
            "--rescan",
            "no"
        ]),
        nmcli(&["-t", "-f", "CONNECTIVITY", "general", "status"]),
    );
    Status {
        ssid: wifi.as_deref().and_then(active_ssid),
        online: connectivity.as_deref().and_then(online),
    }
}

/// How often in a row nothing may be heard before the last answer is given up.
const SILENT: u32 = 2;

/// Joins the answers, so that one that failed does not say "No internet".
#[derive(Debug, Default)]
pub struct Follow {
    now: Status,
    silent: u32,
}

impl Follow {
    pub fn now(&self) -> &Status {
        &self.now
    }

    pub fn take(&mut self, next: Status) {
        self.silent = if next.online.is_some() {
            0
        } else {
            self.silent + 1
        };
        if (1..=SILENT).contains(&self.silent) {
            return;
        }
        self.now = next;
    }
}

/// `nmcli` says "unknown" before it has looked.
fn online(said: &str) -> Option<bool> {
    match said.trim() {
        "full" => Some(true),
        "none" | "limited" | "portal" => Some(false),
        _ => None,
    }
}

async fn nmcli(args: &[&str]) -> Option<String> {
    let run = tokio::process::Command::new("nmcli")
        .args(args)
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(3), run)
        .await
        .ok()?
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The name in the `yes:` line; `nmcli -t` writes `:` and `\` with a `\`.
fn active_ssid(listing: &str) -> Option<String> {
    let name = listing.lines().find_map(|l| l.strip_prefix("yes:"))?;
    let mut out = String::with_capacity(name.len());
    let mut chars = name.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.extend(chars.next()),
            c => out.push(c),
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_without_an_answer_is_not_no_internet() {
        assert_eq!(online("full\n"), Some(true));
        assert_eq!(online("limited\n"), Some(false));
        assert_eq!(online("unknown\n"), None);
        let mut follow = Follow::default();
        assert_eq!(follow.now().online, None);
        let told = |online| Status {
            ssid: Some("Truck".into()),
            online,
        };
        follow.take(told(Some(true)));
        for left in [Some(true), Some(true), None] {
            follow.take(Status::default());
            assert_eq!(follow.now().online, left);
        }
        follow.take(told(Some(false)));
        assert_eq!(follow.now(), &told(Some(false)));
    }

    #[test]
    fn the_connected_network_is_found_and_unescaped() {
        let listing = "no:Neighbour\nyes:Truck\\: 5 GHz\nno:Other\n";
        assert_eq!(active_ssid(listing).as_deref(), Some("Truck: 5 GHz"));
        assert_eq!(active_ssid("no:Neighbour\n"), None);
        assert_eq!(active_ssid("yes:\n"), None);
    }
}
