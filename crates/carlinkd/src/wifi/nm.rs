//! NetworkManager over D-Bus. The rules for the user `carlink` are in
//! `deploy/polkit/50-carlink-wifi.rules`. They do not let it change profiles, because
//! that is also the right to read all passwords: the root helper `carlink-intent` saves
//! and removes a network.
//!
//! Never run on the Pi yet: written from the D-Bus reference of NetworkManager 1.52.

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use carlink_apps::process::{self, ChildEnv};
use carlink_apps::waydroid::HELPER_PATH;
use carlink_core::wifi::{NewWifi, WifiKey as Key, WifiPassword, WifiTrouble};
use carlink_core::{ServiceError, ServiceResult};
use futures_util::{FutureExt, StreamExt};
use tokio::time::{Instant, timeout};
use zbus::message::Type;
use zbus::wire::{OwnedObjectPath, OwnedVariant, Variant};
use zbus::{Connection, MatchRule, MessageStream, Proxy};

use super::Radio;
use super::plan::{Around, Phase, Profile, Sight, answers, shown};

const NM: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const SETTINGS: &str = "/org/freedesktop/NetworkManager/Settings";
const SETTINGS_IFACE: &str = "org.freedesktop.NetworkManager.Settings";
const PROFILE_IFACE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device";
const WIRELESS_IFACE: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const POINT_IFACE: &str = "org.freedesktop.NetworkManager.AccessPoint";
const ACTIVE_IFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const IP4_IFACE: &str = "org.freedesktop.NetworkManager.IP4Config";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// Longest wait for one answer.
const ANSWER: Duration = Duration::from_secs(8);

/// Longest wait for the root helper, which waits up to 10 s for each of two answers.
const HELPER: Duration = Duration::from_secs(25);

/// The profiles are read again after this time, also when none came or went.
const PROFILES: Duration = Duration::from_secs(60);

/// The neighbour table of the kernel.
const NEIGHBOURS: &str = "/proc/net/arp";

/// States of a device.
mod state {
    pub const DISCONNECTED: u32 = 30;
    pub const PREPARE: u32 = 40;
    pub const NEED_AUTH: u32 = 60;
    pub const ACTIVATED: u32 = 100;
    pub const FAILED: u32 = 120;
}

type Props = HashMap<String, OwnedVariant>;

/// A network that NetworkManager knows, and its object.
#[derive(Debug, Clone)]
struct Stored {
    path: OwnedObjectPath,
    profile: Profile,
}

/// The connection to NetworkManager for one Wi-Fi device.
pub struct Nm {
    conn: Connection,
    device: OwnedObjectPath,
    /// `StateChanged` of the device.
    news: MessageStream,
    /// What `known` was read from, and when.
    listed: Vec<OwnedObjectPath>,
    read: Option<Instant>,
    known: Vec<Stored>,
}

/// The words of NetworkManager can hold the name of a network, and errors are logged:
/// only what kind of error it was goes on.
fn failed(e: zbus::Error) -> ServiceError {
    match e {
        zbus::Error::MethodError(kind, ..) => ServiceError::backend(kind.as_str()),
        e => ServiceError::backend(e),
    }
}

/// zbus has no reply timeout of its own.
async fn bounded<T>(work: impl Future<Output = zbus::Result<T>>) -> ServiceResult<T> {
    timeout(ANSWER, work)
        .await
        .map_err(|_| ServiceError::timeout("NetworkManager did not answer"))?
        .map_err(failed)
}

async fn proxy<'a>(conn: &Connection, path: &'a str, iface: &'a str) -> zbus::Result<Proxy<'a>> {
    Proxy::new(conn, NM, path, iface).await
}

async fn all(conn: &Connection, path: &str, iface: &str) -> ServiceResult<Props> {
    bounded(async {
        proxy(conn, path, PROPERTIES)
            .await?
            .call("GetAll", &(iface,))
            .await
    })
    .await
}

fn get<T: TryFrom<OwnedVariant>>(props: &Props, name: &str) -> Option<T> {
    T::try_from(props.get(name)?.clone()).ok()
}

/// Runs the root helper. Its errors hold no names and no passwords.
async fn helper(args: &[&str], stdin: Option<&str>) -> ServiceResult<()> {
    let args = [&["-n", HELPER_PATH], args].concat();
    let out = process::run("sudo", &args, &ChildEnv::inherit(), stdin, HELPER).await?;
    if out.success {
        return Ok(());
    }
    let words: String = out.stderr.trim().chars().take(160).collect();
    Err(ServiceError::backend(words))
}

/// The router broke off the greeting.
const BROKEN_OFF: u32 = 8;

/// NetworkManager wants another password. It stops at `NEED_AUTH` in every join, also
/// in one that works (seen in the logs of the Pi), but then without this reason.
fn is_refusal(state: u32, reason: u32) -> bool {
    state == state::NEED_AUTH && reason == BROKEN_OFF
}

/// Why the device failed. `refused`: see [`is_refusal`].
fn trouble(reason: u32, refused: bool) -> WifiTrouble {
    match reason {
        // No secrets: the password was refused, and there is nobody to ask.
        7 => WifiTrouble::WrongPassword,
        // Also a weak signal or a router that still starts does this.
        BROKEN_OFF if refused => WifiTrouble::WrongPassword,
        // No address, and the ways DHCP can fail.
        5 | 15 | 16 | 17 => WifiTrouble::NoAddress,
        // The network was not found; or it stopped answering.
        53 | 11 => WifiTrouble::OutOfRange,
        _ => WifiTrouble::Failed,
    }
}

impl Nm {
    /// Finds the Wi-Fi device `interface`.
    pub async fn connect(interface: String) -> ServiceResult<Self> {
        let conn = timeout(ANSWER, Connection::system())
            .await
            .map_err(|_| ServiceError::timeout("the system bus did not answer"))?
            .map_err(failed)?;
        let devices: Vec<OwnedObjectPath> = bounded(async {
            proxy(&conn, ROOT, NM)
                .await?
                .call("GetAllDevices", &())
                .await
        })
        .await?;
        for device in devices {
            let props = all(&conn, device.as_str(), DEVICE_IFACE).await?;
            if get::<String>(&props, "Interface").as_deref() != Some(interface.as_str()) {
                continue;
            }
            let rule = MatchRule::builder()
                .msg_type(Type::Signal)
                .path(device.as_str().to_owned())
                .interface(DEVICE_IFACE)
                .member("StateChanged")
                .build()
                .map_err(failed)?;
            let news = bounded(MessageStream::for_match_rule(rule, &conn, None)).await?;
            return Ok(Self {
                conn,
                device,
                news,
                listed: Vec::new(),
                read: None,
                known: Vec::new(),
            });
        }
        Err(ServiceError::unavailable(
            "NetworkManager has no such Wi-Fi",
        ))
    }

    /// Reads the profiles, when there are others than before or it was long ago.
    async fn read_known(&mut self) -> ServiceResult<()> {
        let listed: Vec<OwnedObjectPath> = bounded(async {
            proxy(&self.conn, SETTINGS, SETTINGS_IFACE)
                .await?
                .call("ListConnections", &())
                .await
        })
        .await?;
        if listed == self.listed && self.read.is_some_and(|at| at.elapsed() < PROFILES) {
            return Ok(());
        }
        let mut known = Vec::new();
        for path in &listed {
            // One can go away meanwhile.
            let Ok(settings) = bounded::<HashMap<String, Props>>(async {
                proxy(&self.conn, path.as_str(), PROFILE_IFACE)
                    .await?
                    .call("GetSettings", &())
                    .await
            })
            .await
            else {
                continue;
            };
            known.extend(stored(path, &settings));
        }
        (self.listed, self.read, self.known) = (listed, Some(Instant::now()), known);
        Ok(())
    }

    fn stored(&self, id: &str) -> ServiceResult<OwnedObjectPath> {
        let found = self.known.iter().find(|s| s.profile.id == id);
        found
            .map(|s| s.path.clone())
            .ok_or_else(|| ServiceError::not_found("the network is not known"))
    }

    /// The networks in range, one for each name.
    async fn around(&self) -> ServiceResult<Vec<Around>> {
        let points: Vec<OwnedObjectPath> = bounded(async {
            proxy(&self.conn, self.device.as_str(), WIRELESS_IFACE)
                .await?
                .call("GetAllAccessPoints", &())
                .await
        })
        .await?;
        let mut around: Vec<Around> = Vec::new();
        for point in points {
            // One can go away meanwhile.
            let Ok(props) = all(&self.conn, point.as_str(), POINT_IFACE).await else {
                continue;
            };
            let ssid: Vec<u8> = get(&props, "Ssid").unwrap_or_default();
            // One that hides sends nothing, or zeros.
            if ssid.iter().all(|b| *b == 0) {
                continue;
            }
            let flags = |name| get::<u32>(&props, name).unwrap_or(0);
            let next = Around {
                name: shown(&ssid),
                key: Key::of(flags("Flags"), flags("WpaFlags"), flags("RsnFlags")),
                strength: get(&props, "Strength").unwrap_or(0),
                ssid,
            };
            match around.iter_mut().find(|a| a.name == next.name) {
                Some(old) if old.strength >= next.strength => {}
                Some(old) => *old = next,
                None => around.push(next),
            }
        }
        Ok(around)
    }

    /// The profile in use, and whether its router answers.
    async fn active(&self, active: &str) -> ServiceResult<(Option<Profile>, Option<bool>)> {
        let props = all(&self.conn, active, ACTIVE_IFACE).await?;
        let id: Option<String> = get(&props, "Uuid");
        let mut known = self.known.iter().map(|s| &s.profile);
        let profile = known.find(|p| Some(&p.id) == id.as_ref()).cloned();
        let Some(config) = get::<OwnedObjectPath>(&props, "Ip4Config") else {
            return Ok((profile, None));
        };
        if config.as_str() == "/" {
            return Ok((profile, None));
        }
        let config = all(&self.conn, config.as_str(), IP4_IFACE).await?;
        let gateway: Option<String> = get(&config, "Gateway");
        let table = tokio::fs::read_to_string(NEIGHBOURS).await.ok();
        let answers = gateway
            .zip(table)
            .and_then(|(gateway, table)| answers(&table, &gateway));
        Ok((profile, answers))
    }

    /// The next change of the device as `(state, reason)`.
    async fn next_state(&mut self) -> Option<(u32, u32)> {
        let message = self.news.next().await?.ok()?;
        let (new, _old, reason): (u32, u32, u32) = message.body().deserialize().ok()?;
        Some((new, reason))
    }
}

/// A Wi-Fi network among the profiles.
fn stored(path: &OwnedObjectPath, settings: &HashMap<String, Props>) -> Option<Stored> {
    let connection = settings.get("connection")?;
    if get::<String>(connection, "type")? != "802-11-wireless" {
        return None;
    }
    let wireless = settings.get("802-11-wireless")?;
    // Not a hotspot of our own.
    if get::<String>(wireless, "mode").is_some_and(|mode| mode != "infrastructure") {
        return None;
    }
    Some(Stored {
        path: path.clone(),
        profile: Profile {
            id: get(connection, "uuid")?,
            name: shown(&get::<Vec<u8>>(wireless, "ssid")?),
            hidden: get(wireless, "hidden").unwrap_or(false),
        },
    })
}

#[async_trait]
impl Radio for Nm {
    async fn look(&mut self) -> ServiceResult<Sight> {
        let manager = all(&self.conn, ROOT, NM).await?;
        let device = all(&self.conn, self.device.as_str(), DEVICE_IFACE).await?;
        self.read_known().await?;
        let on = get(&manager, "WirelessEnabled").unwrap_or(false);
        let phase = match get::<u32>(&device, "State").unwrap_or(0) {
            state::DISCONNECTED => Phase::Idle,
            state::ACTIVATED => Phase::Joined,
            s if s < state::DISCONNECTED => Phase::Asleep,
            _ => Phase::Busy,
        };
        let active = get::<OwnedObjectPath>(&device, "ActiveConnection");
        let (joined, router) = match active.filter(|path| path.as_str() != "/") {
            Some(path) => self.active(path.as_str()).await?,
            None => (None, None),
        };
        Ok(Sight {
            on,
            by_itself: get(&device, "Autoconnect").unwrap_or(false),
            phase,
            joined,
            around: if on { self.around().await? } else { Vec::new() },
            known: self.known.iter().map(|s| s.profile.clone()).collect(),
            online: match get::<u32>(&manager, "Connectivity") {
                Some(4) => Some(true),
                Some(1..=3) => Some(false),
                _ => None,
            },
            router,
        })
    }

    async fn changed(&mut self) {
        if self.next_state().await.is_none() {
            // The bus is gone, which the next look finds out.
            std::future::pending::<()>().await;
        }
    }

    async fn scan(&mut self) -> ServiceResult<()> {
        let options: HashMap<&str, Variant<'_>> = HashMap::new();
        bounded(async {
            proxy(&self.conn, self.device.as_str(), WIRELESS_IFACE)
                .await?
                .call("RequestScan", &(options,))
                .await
        })
        .await
    }

    async fn check(&mut self) -> ServiceResult<()> {
        // The answer can take 20 s.
        bounded(async {
            proxy(&self.conn, ROOT, NM)
                .await?
                .call_noreply("CheckConnectivity", &())
                .await
        })
        .await
    }

    async fn set_on(&mut self, on: bool) -> ServiceResult<()> {
        bounded(async {
            proxy(&self.conn, ROOT, PROPERTIES)
                .await?
                .call("Set", &(NM, "WirelessEnabled", Variant::from(on)))
                .await
        })
        .await
    }

    async fn set_by_itself(&mut self, on: bool) -> ServiceResult<()> {
        // Lasts until NetworkManager ends; it is saved nowhere.
        bounded(async {
            proxy(&self.conn, self.device.as_str(), PROPERTIES)
                .await?
                .call("Set", &(DEVICE_IFACE, "Autoconnect", Variant::from(on)))
                .await
        })
        .await
    }

    async fn add(&mut self, network: &NewWifi) -> ServiceResult<()> {
        // Wiped when it goes, as the password itself.
        let text = serde_json::to_string(network)
            .map(WifiPassword::new)
            .map_err(|_| ServiceError::invalid("the network could not be written down"))?;
        helper(&["wifi-add"], Some(text.expose())).await?;
        self.read = None;
        self.read_known().await?;
        self.stored(&network.id).map(|_| ())
    }

    async fn forget(&mut self, id: &str) -> ServiceResult<()> {
        // Asked in any case: one that could not be read is not in our list.
        helper(&["wifi-forget", id], None).await?;
        self.known.retain(|s| s.profile.id != id);
        self.read = None;
        Ok(())
    }

    async fn start(&mut self, id: &str) -> ServiceResult<()> {
        let path = self.stored(id)?;
        let none = OwnedObjectPath::try_from("/").map_err(failed)?;
        let _: OwnedObjectPath = bounded(async {
            proxy(&self.conn, ROOT, NM)
                .await?
                .call("ActivateConnection", &(path, &self.device, none))
                .await
        })
        .await?;
        Ok(())
    }

    async fn join(&mut self, id: &str, limit: Duration) -> Result<(), WifiTrouble> {
        // Old news would be taken for the end of this one.
        while self.next_state().now_or_never().flatten().is_some() {}
        self.start(id).await.map_err(|e| {
            tracing::warn!(error = %e, "NetworkManager did not start to join");
            WifiTrouble::Failed
        })?;
        let end = async {
            // The link before is taken down first; that is no failure of this one.
            let (mut begun, mut refused) = (false, false);
            while let Some((new, reason)) = self.next_state().await {
                refused |= is_refusal(new, reason);
                match new {
                    state::PREPARE => begun = true,
                    state::ACTIVATED if begun => return Ok(()),
                    state::FAILED if begun => return Err(trouble(reason, refused)),
                    ..=state::DISCONNECTED if begun => return Err(trouble(reason, refused)),
                    _ => {}
                }
            }
            Err(WifiTrouble::Failed)
        };
        timeout(limit, end)
            .await
            .unwrap_or(Err(WifiTrouble::Failed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_password_is_told_apart_from_a_network_that_is_away() {
        for refused in [false, true] {
            assert_eq!(trouble(7, refused), WifiTrouble::WrongPassword);
            assert_eq!(trouble(53, refused), WifiTrouble::OutOfRange);
            assert_eq!(trouble(17, refused), WifiTrouble::NoAddress);
            assert_eq!(trouble(1, refused), WifiTrouble::Failed);
        }
        // Thrown out, but nobody wanted another password.
        assert_eq!(trouble(8, false), WifiTrouble::Failed);
        assert_eq!(trouble(8, true), WifiTrouble::WrongPassword);
        assert!(is_refusal(60, 8));
        // Every join that works stops there too.
        assert!(!is_refusal(60, 0) && !is_refusal(120, 8));
    }
}
