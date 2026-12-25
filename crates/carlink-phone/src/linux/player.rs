//! The music of the phone on the system bus: the A2DP transport and the AVRCP
//! player that BlueZ shows for it.

use std::collections::HashMap;
use std::time::Duration;

use carlink_core::config::CurrentConfig;
use carlink_core::time::unix_ms;
use carlink_core::{ServiceError, ServiceResult, Shutdown};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use zbus::message::Type;
use zbus::wire::{OwnedObjectPath, OwnedVariant};
use zbus::{Connection, MatchRule, MessageStream, Proxy};

use super::bluez::{BLUEZ, DEVICE_IFACE, OBJECT_MANAGER, ROOT, device_path, set_prop};
use super::pipewire::prop_str;
use super::{HfpLink, bounded, bus_error, pause, wait_for_signals};
use crate::music::{KeyPress, PhoneKey, PhoneMusicState, PhoneTrack, ProfileKeeper};
use crate::service::COMMAND_TIMEOUT;

const TRANSPORT_IFACE: &str = "org.bluez.MediaTransport1";
const PLAYER_IFACE: &str = "org.bluez.MediaPlayer1";
/// The Audio Source service of the phone.
const AUDIO_SOURCE_UUID: &str = "0000110a-0000-1000-8000-00805f9b34fb";
const WHAT: &str = "BlueZ";
/// The state is read this often without a signal; the setting acts this fast.
const POLL: Duration = Duration::from_secs(1);
/// Signals come in groups; the state is read once for all of them.
const GATHER: Duration = Duration::from_millis(100);
const RETRY: Duration = Duration::from_secs(5);
/// Longest a phone may take to bring its music profile up.
const PROFILE_TIMEOUT: Duration = Duration::from_secs(15);
/// The full volume of the phone: the car has its own knob.
const FULL: u16 = 127;

type Props = HashMap<String, OwnedVariant>;
type Objects = HashMap<OwnedObjectPath, HashMap<String, Props>>;

/// What one look at BlueZ found.
#[derive(Debug, Default)]
struct Seen {
    state: PhoneMusicState,
    /// The phone behind the transport.
    device: Option<String>,
    transport: Option<String>,
    volume: Option<u16>,
    player: Option<String>,
}

fn text(props: &Props, key: &str) -> Option<String> {
    prop_str(props, key).filter(|s| !s.trim().is_empty())
}

fn number(props: &Props, key: &str) -> Option<u64> {
    let value = props.get(key).and_then(|v| u32::try_from(v).ok())?;
    // All ones means that the phone does not know.
    (value != u32::MAX).then_some(u64::from(value))
}

fn track_of(player: &Props, unix_ms: u64) -> Option<PhoneTrack> {
    let track = Props::try_from(player.get("Track")?.clone()).ok()?;
    Some(PhoneTrack {
        title: text(&track, "Title")?,
        artist: text(&track, "Artist"),
        album: text(&track, "Album"),
        duration_ms: number(&track, "Duration").filter(|d| *d > 0),
        position_ms: number(player, "Position"),
        updated_unix_ms: unix_ms,
    })
}

/// The phone that streams, else the first one that could.
fn look(objects: &Objects, prefix: &str, unix_ms: u64) -> Seen {
    let of = |iface: &'static str| {
        let mut found: Vec<(&str, &Props)> = objects
            .iter()
            .filter(|(path, _)| path.as_str().starts_with(prefix))
            .filter_map(|(path, ifaces)| Some((path.as_str(), ifaces.get(iface)?)))
            .collect();
        found.sort_by_key(|(path, _)| *path);
        found
    };
    let streams = |props: &Props| {
        matches!(
            prop_str(props, "State").as_deref(),
            Some("active" | "pending")
        )
    };
    let transports = of(TRANSPORT_IFACE);
    let Some((path, transport)) = transports
        .iter()
        .find(|(_, props)| streams(props))
        .or(transports.first())
    else {
        return Seen::default();
    };
    // `<adapter>/dev_AA_BB_CC_DD_EE_FF/...`
    let end = path[prefix.len()..]
        .find('/')
        .map_or(path.len(), |at| prefix.len() + at);
    let device = &path[..end];
    let below = format!("{device}/");
    let plays = |props: &Props| prop_str(props, "Status").is_some_and(|status| status == "playing");
    let players: Vec<_> = of(PLAYER_IFACE)
        .into_iter()
        .filter(|(path, _)| path.starts_with(&below))
        .collect();
    let player = players
        .iter()
        .find(|(_, props)| plays(props))
        .or(players.first());
    Seen {
        state: PhoneMusicState {
            connected: true,
            streaming: streams(transport),
            playing: player.is_some_and(|(_, props)| plays(props)),
            track: player.and_then(|(_, props)| track_of(props, unix_ms)),
        },
        device: Some(device.to_owned()),
        transport: Some((*path).to_owned()),
        volume: transport.get("Volume").and_then(|v| u16::try_from(v).ok()),
        player: player.map(|(path, _)| (*path).to_owned()),
    }
}

async fn objects(conn: &Connection) -> ServiceResult<Objects> {
    bounded(COMMAND_TIMEOUT, WHAT, async {
        let manager = Proxy::new(conn, BLUEZ, ROOT, OBJECT_MANAGER)
            .await
            .map_err(bus_error)?;
        manager
            .call("GetManagedObjects", &())
            .await
            .map_err(bus_error)
    })
    .await
}

async fn press(conn: &Connection, player: Option<&str>, key: PhoneKey) -> ServiceResult<()> {
    let player =
        player.ok_or_else(|| ServiceError::unavailable("the phone offers no player controls"))?;
    let method = match key {
        PhoneKey::Play => "Play",
        PhoneKey::Pause => "Pause",
        PhoneKey::Next => "Next",
        PhoneKey::Previous => "Previous",
    };
    bounded(COMMAND_TIMEOUT, WHAT, async {
        let player = Proxy::new(conn, BLUEZ, player.to_owned(), PLAYER_IFACE)
            .await
            .map_err(bus_error)?;
        let done = player.call_method(method, &()).await;
        done.map(drop).map_err(bus_error)
    })
    .await
}

/// Connects or disconnects only the music of the phone, in the background.
fn set_profile(conn: &Connection, device: String, on: bool) {
    let conn = conn.clone();
    tokio::spawn(async move {
        let method = if on {
            "ConnectProfile"
        } else {
            "DisconnectProfile"
        };
        let done = bounded(PROFILE_TIMEOUT, WHAT, async {
            let device = Proxy::new(&conn, BLUEZ, device, DEVICE_IFACE)
                .await
                .map_err(bus_error)?;
            let done = device.call_method(method, &(AUDIO_SOURCE_UUID,)).await;
            done.map(drop).map_err(bus_error)
        })
        .await;
        match done {
            Ok(()) => tracing::info!(on, "phone music switched"),
            Err(e) => tracing::info!(on, error = %e, "phone music not switched"),
        }
    });
}

/// Follows the player until shutdown and presses its buttons.
pub(crate) async fn run(
    settings: CurrentConfig,
    link: watch::Receiver<HfpLink>,
    state: watch::Sender<PhoneMusicState>,
    keys: &mut mpsc::Receiver<KeyPress>,
    mut shutdown: Shutdown,
) {
    loop {
        let ended = tokio::select! {
            () = shutdown.wait() => return,
            ended = follow(&settings, &link, &state, keys) => ended,
        };
        state.send_replace(PhoneMusicState::default());
        let Err(e) = ended else { return };
        tracing::debug!(error = %e, "the player of the phone cannot be followed");
        if !pause(RETRY, &mut shutdown).await {
            return;
        }
    }
}

/// `Ok` when nobody is left who could press a button.
async fn follow(
    settings: &CurrentConfig,
    link: &watch::Receiver<HfpLink>,
    state: &watch::Sender<PhoneMusicState>,
    keys: &mut mpsc::Receiver<KeyPress>,
) -> ServiceResult<()> {
    let conn = Connection::system().await.map_err(bus_error)?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(BLUEZ)
        .build()
        .map_err(bus_error)?;
    let mut signals = MessageStream::for_match_rule(rule, &conn, None)
        .await
        .map_err(bus_error)?;
    let adapter = format!("/org/bluez/{}", settings.get().phone.adapter);
    let prefix = format!("{adapter}/");
    let mut keeper = ProfileKeeper::default();
    loop {
        let wanted = settings.get().phone.play_audio;
        let mut seen = look(&objects(&conn).await?, &prefix, unix_ms());
        let connected = seen.state.connected;
        if !wanted {
            // Silent at once, however long the phone takes to drop it.
            seen.state = PhoneMusicState::default();
        }
        let before = state.borrow().clone();
        seen.state.settle(&before);
        if seen.state.streaming
            && !before.streaming
            && seen.volume.is_some_and(|volume| volume != FULL)
            && let Some(transport) = &seen.transport
        {
            let full = OwnedVariant::from(FULL);
            let set = set_prop(&conn, transport, TRANSPORT_IFACE, "Volume", full).await;
            if let Err(e) = set {
                tracing::debug!(error = %e, "the volume of the phone was not set");
            }
        }
        if before.connected != seen.state.connected {
            tracing::info!(connected = seen.state.connected, "phone music");
        }
        if seen.state != before {
            state.send_replace(seen.state.clone());
        }
        let up = link.borrow().clone();
        match keeper.step(Instant::now(), wanted, up.up, connected, up.in_call) {
            Some(true) => {
                if let Some(address) = &up.address {
                    set_profile(&conn, device_path(&adapter, address), true);
                }
            }
            Some(false) => {
                if let Some(device) = seen.device.clone() {
                    set_profile(&conn, device, false);
                }
            }
            None => {}
        }
        tokio::select! {
            key = keys.recv() => {
                let Some((key, reply)) = key else { return Ok(()) };
                let _ = reply.send(press(&conn, seen.player.as_deref(), key).await);
            }
            changed = wait_for_signals(&mut signals, POLL, WHAT) => {
                changed?;
                tokio::time::sleep(GATHER).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::wire::Str;

    fn string(value: &str) -> OwnedVariant {
        OwnedVariant::from(Str::from(value))
    }

    /// Path, interface and properties.
    type Listed<'a> = (&'a str, &'a str, Vec<(&'a str, OwnedVariant)>);

    fn objects(list: Vec<Listed<'_>>) -> Objects {
        let mut all = Objects::new();
        for (path, iface, props) in list {
            let props = props.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
            all.entry(OwnedObjectPath::try_from(path).unwrap())
                .or_default()
                .insert(iface.to_owned(), props);
        }
        all
    }

    const PREFIX: &str = "/org/bluez/hci0/";
    const PHONE: &str = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01";

    #[test]
    fn the_phone_is_read_from_its_transport_and_player() {
        let transport = format!("{PHONE}/sep1/fd0");
        let player = format!("{PHONE}/player0");
        let list = objects(vec![
            (
                &transport,
                TRANSPORT_IFACE,
                vec![
                    ("State", string("pending")),
                    ("Volume", OwnedVariant::from(3u16)),
                ],
            ),
            (
                &player,
                PLAYER_IFACE,
                vec![
                    ("Status", string("playing")),
                    ("Position", OwnedVariant::from(u32::MAX)),
                ],
            ),
        ]);
        let seen = look(&list, PREFIX, 5);
        assert!(seen.state.connected && seen.state.streaming && seen.state.playing);
        assert_eq!(seen.state.track, None);
        assert_eq!(seen.device.as_deref(), Some(PHONE));
        assert_eq!(seen.transport.as_deref(), Some(transport.as_str()));
        assert_eq!(seen.player.as_deref(), Some(player.as_str()));
        assert_eq!(seen.volume, Some(3));
        assert!(!look(&list, "/org/bluez/hci1/", 5).state.connected);
    }

    #[test]
    fn a_track_needs_a_title() {
        let track = |title: &str| {
            let track: Props = [
                ("Title".to_owned(), string(title)),
                ("Artist".to_owned(), string("")),
                ("Duration".to_owned(), OwnedVariant::from(200_000u32)),
            ]
            .into();
            let player: Props = [
                ("Track".to_owned(), OwnedVariant::from(track)),
                ("Position".to_owned(), OwnedVariant::from(1_000u32)),
            ]
            .into();
            track_of(&player, 9)
        };
        assert_eq!(track(""), None);
        let found = track("Song").unwrap();
        assert_eq!((found.title.as_str(), found.artist), ("Song", None));
        assert_eq!(found.duration_ms, Some(200_000));
        assert_eq!((found.position_ms, found.updated_unix_ms), (Some(1_000), 9));
    }
}
