//! What the car is told over iAP2: the track, the phone call, the next turn and,
//! for a test when parked, a made-up route.

use std::sync::Arc;
use std::time::{Duration, Instant};

use carlink_core::nav::{Guidance, GuidanceState, Turn, TurnKind};
use carlink_core::time::unix_ms;
use carlink_core::{CallState, CallStatus, Stamp, VehicleBus, VehicleState, WaitingCall};
use carlink_iap2::{CallStateUpdate, Iap2Command, NowPlayingUpdate};
use tokio::sync::{mpsc, watch};
use tokio::time::MissedTickBehavior;

use crate::hub::{Hub, Snapshot};
use crate::media::{Owner, owner};

/// At most two updates per second.
const EVERY: Duration = Duration::from_millis(500);

/// The car counts the position on by itself; a jump larger than this is told.
const JUMP_MS: i64 = 3_000;

fn millis(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn now_playing(state: &Snapshot, unix_ms: u64) -> Option<NowPlayingUpdate> {
    if owner(state) == Owner::Video && state.video.open {
        let video = &state.video;
        let ms = |s: f64| (s.max(0.0) * 1_000.0) as u32;
        return Some(NowPlayingUpdate {
            title: video.title.clone().unwrap_or_else(|| "YouTube".into()),
            artist: None,
            album: None,
            duration_ms: video.duration_s.map(ms),
            position_ms: video.position_s.map(ms),
            playing: video.playing,
        });
    }
    state.now.as_ref().map(|now| {
        let since = if now.playing {
            unix_ms.saturating_sub(now.updated_unix_ms)
        } else {
            0
        };
        NowPlayingUpdate {
            title: now.title.clone(),
            artist: now.artist.clone(),
            album: now.album.clone(),
            duration_ms: now.duration_ms.map(millis),
            position_ms: now.position_ms.map(|p| {
                let at = p.saturating_add(since);
                millis(now.duration_ms.map_or(at, |d| at.min(d)))
            }),
            playing: now.playing,
        }
    })
}

/// `true` when the car cannot know `new` from `last`, sent `ago`.
fn is_news(last: &NowPlayingUpdate, new: &NowPlayingUpdate, ago: Duration) -> bool {
    let still = |u: &NowPlayingUpdate| NowPlayingUpdate {
        position_ms: None,
        ..u.clone()
    };
    if still(last) != still(new) {
        return true;
    }
    match (last.position_ms, new.position_ms) {
        (Some(then), Some(now)) => {
            let counted = if last.playing {
                ago.as_millis() as i64
            } else {
                0
            };
            (i64::from(now) - i64::from(then) - counted).abs() > JUMP_MS
        }
        (then, now) => then != now,
    }
}

/// Every call as the car is told about it: the current one, the one on hold behind
/// it and the one that waits.
fn calls(state: &CallState) -> Vec<CallStateUpdate> {
    let other = |call: &Option<WaitingCall>, status| {
        call.as_ref().map(|call| CallStateUpdate {
            status,
            incoming: call.incoming,
            number: call.number.clone(),
            name: call.name.clone(),
        })
    };
    let current = state.status.is_in_call().then(|| CallStateUpdate {
        status: state.status,
        incoming: state.incoming,
        number: state.number.clone(),
        name: state.name.clone(),
    });
    current
        .into_iter()
        .chain(other(&state.held, CallStatus::Held))
        .chain(other(&state.waiting, CallStatus::Incoming))
        .collect()
}

/// Reports changes until the link ends.
pub async fn run(hub: Arc<Hub>, commands: mpsc::Sender<Iap2Command>) {
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut told = Vec::new();
    let mut playing: Option<(NowPlayingUpdate, Instant)> = None;
    loop {
        tick.tick().await;
        let (state, track) = hub.read(|s| (s.call.clone(), now_playing(s, unix_ms())));
        let now = calls(&state);
        if now != told {
            told = now.clone();
            if commands.send(Iap2Command::Calls(now)).await.is_err() {
                return;
            }
        }
        let track = match (&playing, track) {
            // Nothing was told yet, so there is nothing to clear.
            (None, None) => continue,
            (_, track) => track.unwrap_or_default(),
        };
        let news = playing
            .as_ref()
            .is_none_or(|(last, at)| is_news(last, &track, at.elapsed()));
        if news {
            playing = Some((track.clone(), Instant::now()));
            if commands.send(Iap2Command::NowPlaying(track)).await.is_err() {
                return;
            }
        }
    }
}

/// Tells the car the next turn each time the source does, also an unchanged one: the
/// displays give up a route that is not told again. A route that is over is told once.
pub async fn turns(
    mut turns: watch::Receiver<Option<Guidance>>,
    mut wanted: watch::Receiver<bool>,
    commands: mpsc::Sender<Iap2Command>,
) {
    let mut told: Option<Guidance> = None;
    let mut asks = true;
    loop {
        let now = turns.borrow_and_update().clone();
        if now.is_some() || told.is_some() {
            told = now.clone();
            let command = Iap2Command::RouteGuidance(now);
            if commands.send(command).await.is_err() {
                return;
            }
        }
        tokio::select! {
            changed = turns.changed() => if changed.is_err() {
                if told.is_some() {
                    let _ = commands.send(Iap2Command::RouteGuidance(None)).await;
                }
                return;
            },
            changed = wanted.changed(), if asks => match changed {
                Ok(()) => {
                    wanted.borrow_and_update();
                }
                Err(_) => asks = false,
            },
        }
    }
}

/// How often the demo route looks at the speed.
const DEMO_STEP: Duration = Duration::from_millis(200);
/// Seconds to each turn of the demo route.
const DEMO_LEG_S: u32 = 11;
/// What the distance falls by each second.
const DEMO_SPEED: u32 = 50;
/// The end of the demo route: five turns and 5 s at the destination.
const DEMO_S: u32 = 60;
const DEMO_TURNS: [(TurnKind, &str); 5] = [
    (TurnKind::Straight, "TEST Straight"),
    (TurnKind::Left, "TEST Left"),
    (TurnKind::Right, "TEST Right"),
    (TurnKind::Roundabout { exit: 2 }, "TEST Exit 2"),
    (TurnKind::Arrive, "TEST Arrive"),
];

/// Below this the car stands still, m/s.
const STILL_MPS: f32 = 0.3;
/// A speed older than this is not known, ms.
const SPEED_MAX_AGE_MS: u64 = 3_000;

/// `true` only when the speed is known to be zero.
fn stands_still(vehicle: &VehicleState, now: Stamp) -> bool {
    vehicle
        .speed_mps
        .is_some_and(|v| v.is_fresh(now, SPEED_MAX_AGE_MS) && v.value < STILL_MPS)
}

/// The demo route `second` seconds after its start; `None` when it is over.
fn demo_route(second: u32, arrival: u64) -> Option<Guidance> {
    if second >= DEMO_S {
        return None;
    }
    let leg = DEMO_LEG_S * DEMO_SPEED;
    let last = DEMO_TURNS.len() - 1;
    let passed = (second / DEMO_LEG_S) as usize;
    let arrived = passed > last;
    let at = passed.min(last);
    let metres = if arrived {
        0
    } else {
        leg - second % DEMO_LEG_S * DEMO_SPEED
    };
    let turns = DEMO_TURNS[at..].iter().map(|(kind, road)| Turn {
        kind: *kind,
        road: Some((*road).into()),
        metres: Some(leg),
    });
    let road = at.checked_sub(1).map_or("TEST Start", |i| DEMO_TURNS[i].1);
    Some(Guidance {
        state: if arrived {
            GuidanceState::Arrived
        } else {
            GuidanceState::Active
        },
        app: None,
        road: Some(road.into()),
        destination: Some("TEST Arrive".into()),
        turns: turns.collect(),
        metres_to_turn: Some(metres),
        metres_left: Some(metres + leg * (last - at) as u32),
        seconds_left: Some(u64::from((DEMO_S - 5).saturating_sub(second))),
        arrival: Some(arrival),
    })
}

/// Shows the demo route once, from when the car wants turns and stands still.
/// It ends at the first movement, and when the speed is no longer known.
pub async fn demo(
    vehicle: VehicleBus,
    wanted: watch::Receiver<bool>,
    commands: mpsc::Sender<Iap2Command>,
) {
    let still = || vehicle.read(|v| stands_still(v, Stamp::now()));
    let mut tick = tokio::time::interval(DEMO_STEP);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if *wanted.borrow() && still() {
            break;
        }
    }
    tracing::info!("the demo route starts");
    let start = tokio::time::Instant::now();
    let arrival = unix_ms() / 1_000 + u64::from(DEMO_S - 5);
    let mut told = None;
    loop {
        let second = start.elapsed().as_secs() as u32;
        let route = demo_route(second, arrival).filter(|_| still());
        let over = route.is_none();
        if (over || told != Some(second))
            && commands
                .send(Iap2Command::RouteGuidance(route))
                .await
                .is_err()
        {
            return;
        }
        if over {
            tracing::info!(second, "the demo route is over");
            return;
        }
        told = Some(second);
        tick.tick().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::{DataSource, VehicleReading, VehicleSample};

    fn drive(vehicle: &VehicleBus, mps: f32) {
        let sample = VehicleSample::SpeedMps(mps);
        vehicle.apply(&VehicleReading::now(DataSource::Iap2Location, sample));
    }

    /// The demo with a car that wants turns.
    fn demo_rig() -> (VehicleBus, watch::Sender<bool>, mpsc::Receiver<Iap2Command>) {
        let vehicle = VehicleBus::new(5_000);
        let (wanted, wants) = watch::channel(true);
        let (commands, told) = mpsc::channel(16);
        tokio::spawn(demo(vehicle.clone(), wants, commands));
        (vehicle, wanted, told)
    }

    async fn route(told: &mut mpsc::Receiver<Iap2Command>) -> Option<Guidance> {
        match told.recv().await {
            Some(Iap2Command::RouteGuidance(route)) => route,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn turns_are_told_each_time_when_asked_and_at_their_end() {
        let at = |metres| {
            Some(Guidance {
                metres_to_turn: Some(metres),
                ..Guidance::default()
            })
        };
        let (source, seen) = watch::channel(None);
        let (wanted, wants) = watch::channel(false);
        let (commands, mut told) = mpsc::channel(16);
        let task = tokio::spawn(turns(seen.clone(), wants, commands));
        let second = Duration::from_secs(1);
        let quiet = tokio::time::timeout(second, told.recv()).await;
        assert!(quiet.is_err(), "there is no route to end");
        source.send_replace(at(300));
        assert_eq!(route(&mut told).await, at(300));
        source.send_replace(at(300));
        assert_eq!(route(&mut told).await, at(300), "it keeps the route alive");
        let quiet = tokio::time::timeout(second, told.recv()).await;
        assert!(quiet.is_err(), "the source said nothing");
        wanted.send_replace(true);
        assert_eq!(route(&mut told).await, at(300), "the car asked");
        source.send_replace(None);
        assert_eq!(route(&mut told).await, None);
        wanted.send_replace(false);
        wanted.send_replace(true);
        let quiet = tokio::time::timeout(second, told.recv()).await;
        assert!(quiet.is_err(), "it knows that there is no route");

        // A new link begins with what is known.
        source.send_replace(at(200));
        let (commands, mut anew) = mpsc::channel(16);
        tokio::spawn(turns(seen, wanted.subscribe(), commands));
        assert_eq!(route(&mut anew).await, at(200));
        assert_eq!(route(&mut told).await, at(200));
        drop(source);
        assert_eq!(route(&mut told).await, None);
        assert_eq!(route(&mut anew).await, None);
        task.await.unwrap();
        assert!(told.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn the_demo_shows_every_turn_in_a_minute_and_ends() {
        let (vehicle, _wanted, mut told) = demo_rig();
        drive(&vehicle, 0.0);
        let mut kinds = Vec::new();
        let first = route(&mut told).await.unwrap();
        let start = tokio::time::Instant::now();
        let mut next = Some(first);
        while let Some(shown) = next {
            let names = shown.turns.iter().map(|t| &t.road).chain([&shown.road]);
            for name in names.chain([&shown.destination]) {
                assert!(name.as_ref().unwrap().starts_with("TEST"));
            }
            assert!(shown.metres_to_turn.unwrap() <= 550);
            if kinds.last() != Some(&shown.turns[0].kind) {
                kinds.push(shown.turns[0].kind);
            }
            if shown.state == GuidanceState::Arrived {
                assert_eq!(shown.metres_left, Some(0));
            }
            next = route(&mut told).await;
        }
        assert_eq!(kinds, DEMO_TURNS.map(|(kind, _)| kind));
        assert_eq!(start.elapsed().as_secs(), 60);
        assert!(told.recv().await.is_none(), "it runs once");
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_movement_ends_the_demo() {
        let (vehicle, _wanted, mut told) = demo_rig();
        drive(&vehicle, 0.0);
        for _ in 0..5 {
            assert!(route(&mut told).await.is_some());
        }
        drive(&vehicle, 0.5);
        let moved = tokio::time::Instant::now();
        assert_eq!(route(&mut told).await, None);
        assert!(moved.elapsed() <= DEMO_STEP);
        drive(&vehicle, 0.0);
        assert!(told.recv().await.is_none(), "it does not come back");
    }

    #[tokio::test(start_paused = true)]
    async fn the_demo_waits_for_the_question_and_for_a_known_speed_of_zero() {
        let (vehicle, wanted, mut told) = demo_rig();
        let minute = Duration::from_secs(60);
        let quiet = tokio::time::timeout(minute, told.recv());
        assert!(quiet.await.is_err(), "the speed is not known");
        drive(&vehicle, 10.0);
        let quiet = tokio::time::timeout(minute, told.recv());
        assert!(quiet.await.is_err(), "the car drives");
        wanted.send_replace(false);
        drive(&vehicle, 0.0);
        let quiet = tokio::time::timeout(minute, told.recv());
        assert!(quiet.await.is_err(), "the car did not ask");
        wanted.send_replace(true);
        assert!(route(&mut told).await.is_some());
    }

    #[test]
    fn an_old_speed_is_no_speed() {
        let vehicle = VehicleBus::new(5_000);
        drive(&vehicle, 0.0);
        let now = Stamp::now();
        let later = Stamp::new(now.mono_ms + SPEED_MAX_AGE_MS + 1, now.unix_ms);
        assert!(vehicle.read(|v| stands_still(v, now)));
        assert!(!vehicle.read(|v| stands_still(v, later)));
    }

    fn at(position_ms: u32, playing: bool) -> NowPlayingUpdate {
        NowPlayingUpdate {
            title: "Song".into(),
            position_ms: Some(position_ms),
            playing,
            ..NowPlayingUpdate::default()
        }
    }

    #[test]
    fn a_running_track_is_told_once_and_a_jump_again() {
        let ten = Duration::from_secs(10);
        assert!(!is_news(&at(0, true), &at(10_400, true), ten));
        assert!(is_news(&at(0, true), &at(60_000, true), ten));
        assert!(is_news(&at(0, true), &at(10_000, false), ten));
        assert!(!is_news(&at(500, false), &at(500, false), ten));
    }

    #[test]
    fn the_car_is_told_about_every_call() {
        assert_eq!(calls(&CallState::default()), []);
        let party = |number: &str, incoming| {
            Some(WaitingCall {
                number: Some(number.into()),
                name: None,
                incoming,
            })
        };
        let state = CallState {
            status: CallStatus::Active,
            incoming: true,
            number: Some("1".into()),
            held: party("2", false),
            waiting: party("3", true),
            ..CallState::default()
        };
        let told: Vec<_> = calls(&state)
            .into_iter()
            .map(|c| (c.number.unwrap(), c.status, c.incoming))
            .collect();
        assert_eq!(
            told,
            [
                ("1".into(), CallStatus::Active, true),
                ("2".into(), CallStatus::Held, false),
                ("3".into(), CallStatus::Incoming, true),
            ]
        );
    }
}
