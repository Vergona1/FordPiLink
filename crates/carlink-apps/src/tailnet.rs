//! Who is asking over Tailscale.
//!
//! The setup page also listens on the Pi's Tailscale address. That network is
//! encrypted and every device in it is signed in, so the owner may pair one of
//! their own devices there without the QR code of the car screen. Being in the
//! network is not enough, because it can be shared: `tailscaled` is asked whose
//! device it is.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;

/// How long the local Tailscale service may take to answer.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// `true` for an address that Tailscale gives to devices (100.64.0.0/10).
pub fn is_tailnet_address(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..128).contains(&b)
}

/// Asks the `tailscale` program on this Pi.
#[derive(Debug, Clone)]
pub struct Tailnet {
    program: PathBuf,
    /// Sign-in names of the people whose devices may pair themselves.
    users: Vec<String>,
    /// Full name of the Pi in the network, once known.
    name: Option<String>,
}

impl Tailnet {
    /// `users` as in `http.tailscale_users`. Empty means the person who owns
    /// the Pi in Tailscale; a Pi that only carries a tag belongs to nobody.
    pub fn new(users: &[String]) -> Self {
        Self::with_program("tailscale".into(), users)
    }

    pub(crate) fn with_program(program: PathBuf, users: &[String]) -> Self {
        Self {
            program,
            users: users.to_vec(),
            name: None,
        }
    }

    /// One that knows its name and can ask nobody.
    #[cfg(test)]
    pub(crate) fn named(name: &str) -> Self {
        Self {
            name: Some(name.into()),
            ..Self::with_program("no-such-program-here".into(), &[])
        }
    }

    /// Asks for the full name of the Pi. `false` when there was no answer.
    pub async fn learn_name(&mut self) -> bool {
        let Some(me) = self.status().await else {
            return false;
        };
        self.name = own_name(&me);
        true
    }

    /// The full name of the Pi (`car.example.ts.net`).
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    async fn status(&self) -> Option<Value> {
        self.ask(&["status", "--json", "--peers=false"]).await
    }

    /// `true` when the device behind `peer` is one of the owner's. Any doubt,
    /// also no answer, is a no.
    pub async fn is_owners(&self, peer: SocketAddr) -> bool {
        let SocketAddr::V4(v4) = peer else {
            return false;
        };
        if !is_tailnet_address(*v4.ip()) {
            return false;
        }
        let Some(who) = self.ask(&["whois", "--json", &peer.to_string()]).await else {
            return false;
        };
        let me = if self.users.is_empty() {
            self.status().await
        } else {
            None
        };
        allowed(&who, me.as_ref(), &self.users)
    }

    async fn ask(&self, args: &[&str]) -> Option<Value> {
        let output = tokio::process::Command::new(&self.program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(ANSWER_WAIT, output).await {
            Ok(Ok(out)) if out.status.success() => serde_json::from_slice(&out.stdout).ok(),
            Ok(Ok(_)) => None,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "tailscale could not be asked");
                None
            }
            Err(_) => {
                tracing::warn!("tailscale did not answer in time");
                None
            }
        }
    }
}

/// The name in the answer of `status`, without the final dot.
fn own_name(me: &Value) -> Option<String> {
    let name = me["Self"]["DNSName"].as_str()?.trim_end_matches('.');
    name.contains('.').then(|| name.to_ascii_lowercase())
}

/// `true` when `node` carries a tag: then it belongs to no person.
fn tagged(node: &Value) -> bool {
    node["Tags"].as_array().is_some_and(|tags| !tags.is_empty())
}

/// The decision, from the answers of `whois` and `status`.
fn allowed(who: &Value, me: Option<&Value>, users: &[String]) -> bool {
    let node = &who["Node"];
    if !node.is_object() || tagged(node) {
        return false;
    }
    if users.is_empty() {
        let Some(me) = me.map(|m| &m["Self"]).filter(|m| !tagged(m)) else {
            return false;
        };
        let theirs = node["User"].as_u64().filter(|id| *id != 0);
        return theirs.is_some() && theirs == me["UserID"].as_u64();
    }
    let name = who["UserProfile"]["LoginName"].as_str().unwrap_or_default();
    !name.is_empty() && users.iter().any(|u| u.trim().eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn addresses_of_the_tailnet() {
        for (ip, want) in [
            ("100.64.0.1", true),
            ("100.127.255.254", true),
            ("100.63.0.1", false),
            ("100.128.0.1", false),
            ("192.168.1.5", false),
        ] {
            assert_eq!(is_tailnet_address(ip.parse().unwrap()), want, "{ip}");
        }
    }

    #[test]
    fn only_a_device_of_the_owner_is_let_in() {
        let who =
            |id: u64, name: &str| json!({"Node": {"User": id}, "UserProfile": {"LoginName": name}});
        let me = json!({"Self": {"UserID": 7}});
        assert!(allowed(&who(7, "a@example.org"), Some(&me), &[]));
        assert!(!allowed(&who(8, "b@example.org"), Some(&me), &[]));
        assert!(!allowed(&who(7, "a@example.org"), None, &[]));
        assert!(!allowed(&json!({}), Some(&me), &[]));
        assert!(!allowed(&json!({}), Some(&json!({})), &[]));

        // Nobody owns a tagged Pi, and a tagged device is nobody's.
        let tagged_pi = json!({"Self": {"UserID": 7, "Tags": ["tag:car"]}});
        assert!(!allowed(&who(7, "a@example.org"), Some(&tagged_pi), &[]));
        let mut server = who(7, "a@example.org");
        server["Node"]["Tags"] = json!(["tag:server"]);
        let users = ["A@example.org".to_string()];
        assert!(!allowed(&server, Some(&me), &[]));
        assert!(!allowed(&server, None, &users));

        // A name from the configuration works for a tagged Pi too.
        assert!(allowed(&who(7, "a@example.org"), None, &users));
        assert!(!allowed(&who(7, "b@example.org"), None, &users));
        assert!(!allowed(&who(7, ""), None, &[String::new()]));
    }

    #[test]
    fn the_name_of_the_pi() {
        let status = |name: &str| json!({"Self": {"DNSName": name}});
        assert_eq!(
            own_name(&status("Car.tail1.ts.net.")).as_deref(),
            Some("car.tail1.ts.net")
        );
        assert_eq!(own_name(&status("")), None);
        assert_eq!(own_name(&json!({})), None);
    }

    #[tokio::test]
    async fn no_answer_is_a_no() {
        let users = ["a@example.org".to_string()];
        let tailnet = Tailnet::with_program("no-such-program-here".into(), &users);
        assert!(!tailnet.is_owners("100.64.0.9:1".parse().unwrap()).await);
        assert!(!tailnet.is_owners("192.168.1.9:1".parse().unwrap()).await);
    }
}
