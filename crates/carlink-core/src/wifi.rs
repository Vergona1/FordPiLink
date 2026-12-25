//! Wi-Fi as the car screen shows it, and what it may ask for.
//!
//! A network goes by its name, as in the settings of a phone: two routers with one
//! name are one row. The password of a network goes one way only, from the keyboard
//! to NetworkManager; nothing here can say it.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Shortest and longest password of WPA2 and WPA3.
pub const PASSWORD_CHARS: std::ops::RangeInclusive<usize> = 8..=63;

/// Longest name of a network, bytes.
pub const MAX_NAME_BYTES: usize = 32;

/// The password of a network. It has no way into a log: `Debug` hides it, and its
/// memory is wiped.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WifiPassword(String);

impl WifiPassword {
    /// Takes over what was typed.
    pub fn new(typed: impl Into<String>) -> Self {
        Self(typed.into())
    }

    /// Whether a network could have it.
    pub fn is_possible(&self) -> bool {
        PASSWORD_CHARS.contains(&self.0.len()) && self.0.bytes().all(|b| (32..127).contains(&b))
    }

    /// The password itself. Only for the call to NetworkManager.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for WifiPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WifiPassword([REDACTED])")
    }
}

impl Drop for WifiPassword {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        bytes.fill(0);
        // Keep the optimiser from dropping the fill of a buffer about to be freed.
        std::hint::black_box(&bytes);
    }
}

/// What a network asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiLock {
    /// Nothing.
    Open,
    /// A password.
    #[default]
    Password,
    /// Something the car cannot do: a user name, or a lock of the oldest kind.
    Unsupported,
}

/// How a network protects itself, as far as we can join it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiKey {
    /// Nothing.
    Open,
    /// Encrypted without a password.
    Owe,
    /// WPA2, or WPA2 and WPA3.
    Psk,
    /// WPA3 only.
    Sae,
    /// Anything else.
    Unsupported,
}

impl WifiKey {
    /// What it asks the driver for.
    pub fn lock(self) -> WifiLock {
        match self {
            Self::Open | Self::Owe => WifiLock::Open,
            Self::Psk | Self::Sae => WifiLock::Password,
            Self::Unsupported => WifiLock::Unsupported,
        }
    }

    /// From the flags of an access point.
    pub fn of(flags: u32, wpa: u32, rsn: u32) -> Self {
        const PRIVACY: u32 = 0x1;
        const PSK: u32 = 0x100;
        const SAE: u32 = 0x400;
        const OWE: u32 = 0x800;
        let all = wpa | rsn;
        if all & PSK != 0 {
            Self::Psk
        } else if all & SAE != 0 {
            Self::Sae
        } else if all & OWE != 0 {
            Self::Owe
        } else if all & 0x2200 == 0 && flags & PRIVACY == 0 {
            // Also an open one that offers itself encrypted beside it.
            Self::Open
        } else {
            Self::Unsupported
        }
    }
}

/// A network to save in NetworkManager. It goes to the root helper as JSON on its
/// stdin, because it holds the password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewWifi {
    /// UUID of the profile.
    pub id: String,
    /// Its name as text.
    pub name: String,
    /// The name as it is sent; it need not be text.
    pub ssid: Vec<u8>,
    /// How it protects itself.
    pub key: WifiKey,
    /// It does not say its name by itself.
    pub hidden: bool,
    /// Its password, unless it has none.
    pub password: Option<WifiPassword>,
}

/// One network.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WifiNetwork {
    /// Its name.
    pub name: String,
    /// 1 to 3 while it is in range, 0 when it is not.
    pub bars: u8,
    /// What it asks for.
    pub lock: WifiLock,
    /// It was joined before, so no password is asked for.
    pub known: bool,
    /// It does not say its name, so nobody knows whether it is in range.
    pub hidden: bool,
}

/// Why a network could not be joined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiTrouble {
    /// The password is not the right one.
    WrongPassword,
    /// It is not there.
    OutOfRange,
    /// It let the car in, but gave it no address.
    NoAddress,
    /// The car cannot join a network of this kind.
    Unsupported,
    /// Anything else.
    Failed,
}

/// Wi-Fi right now.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WifiState {
    /// There is a Wi-Fi that can be used. `false` also until that is known.
    pub available: bool,
    /// The switch.
    pub on: bool,
    /// The network in use.
    pub joined: Option<String>,
    /// The network that is being joined because somebody asked for it.
    pub joining: Option<String>,
    /// The last network that somebody asked for and that could not be joined.
    pub failed: Option<(String, WifiTrouble)>,
    /// The internet can be reached; `None` while that is not known.
    pub online: Option<bool>,
    /// Known networks and those in range, the strongest first.
    pub networks: Vec<WifiNetwork>,
    /// The networks around have been looked for, so an empty list means there are none.
    pub looked: bool,
}

impl WifiState {
    /// The network with this name.
    pub fn network(&self, name: &str) -> Option<&WifiNetwork> {
        self.networks.iter().find(|n| n.name == name)
    }

    /// Why the network with this name could not be joined.
    pub fn trouble(&self, name: &str) -> Option<WifiTrouble> {
        let failed = self.failed.as_ref();
        failed.filter(|(of, _)| of == name).map(|(_, why)| *why)
    }
}

/// Wi-Fi commands from Settings. Their effect shows in [`WifiState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WifiCommand {
    /// The list of networks is on the screen. Said again every few seconds while it
    /// is: only then the car looks around although a network is joined.
    Look,
    /// The switch. Off lasts until the next start of the daemon at most, because
    /// Wi-Fi is the only other way into the car.
    SetOn {
        /// New state.
        on: bool,
    },
    /// Join a network. When that does not work the car goes back to the one before.
    Join {
        /// Its name.
        name: String,
        /// Its password; `None` for a known network and for one without.
        #[serde(default)]
        password: Option<WifiPassword>,
        /// It does not say its name, so it is not in the list.
        #[serde(default)]
        hidden: bool,
    },
    /// Forget a network and its password.
    Forget {
        /// Its name.
        name: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_never_shows_itself() {
        let command = WifiCommand::Join {
            name: "Truck".into(),
            password: Some(WifiPassword::new("s3cret pass")),
            hidden: false,
        };
        let shown = format!("{command:?} {command:#?}");
        assert!(shown.contains("REDACTED") && !shown.contains("s3cret"));
        // Spaces belong to it.
        assert_eq!(WifiPassword::new(" a b ").expose(), " a b ");
    }

    #[test]
    fn a_password_has_8_to_63_characters_of_ascii() {
        for (typed, possible) in [
            ("1234567".to_owned(), false),
            ("12345678".to_owned(), true),
            (" ~!\"\\'€€".to_owned(), false),
            ("        ".to_owned(), true),
            ("x".repeat(63), true),
            ("a".repeat(64), false),
            ("tab\tinside".to_owned(), false),
        ] {
            let len = typed.len();
            assert_eq!(WifiPassword::new(typed).is_possible(), possible, "{len}");
        }
    }

    #[test]
    fn a_trouble_belongs_to_its_network() {
        let state = WifiState {
            failed: Some(("Truck".into(), WifiTrouble::WrongPassword)),
            ..WifiState::default()
        };
        assert_eq!(state.trouble("Truck"), Some(WifiTrouble::WrongPassword));
        assert_eq!(state.trouble("Home"), None);
    }

    #[test]
    fn the_lock_comes_from_the_flags() {
        for (flags, key) in [
            ((0, 0, 0), WifiKey::Open),
            ((0, 0, 0x1000), WifiKey::Open),
            ((1, 0, 0), WifiKey::Unsupported),
            ((1, 0, 0x188), WifiKey::Psk),
            ((1, 0x144, 0x144), WifiKey::Psk),
            ((1, 0, 0x588), WifiKey::Psk),
            ((1, 0, 0x488), WifiKey::Sae),
            ((1, 0, 0x888), WifiKey::Owe),
            ((1, 0, 0x288), WifiKey::Unsupported),
            ((1, 0, 0x2088), WifiKey::Unsupported),
        ] {
            assert_eq!(WifiKey::of(flags.0, flags.1, flags.2), key, "{flags:x?}");
        }
    }
}
