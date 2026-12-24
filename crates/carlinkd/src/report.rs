//! What the car is told over iAP2: the track and the phone call.

use std::sync::Arc;
use std::time::{Duration, Instant};

use carlink_core::time::unix_ms;
use carlink_core::{CallState, CallStatus, WaitingCall};
use carlink_iap2::{CallStateUpdate, Iap2Command, NowPlayingUpdate};
use tokio::sync::mpsc;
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

#[cfg(test)]
mod tests {
    use super::*;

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
