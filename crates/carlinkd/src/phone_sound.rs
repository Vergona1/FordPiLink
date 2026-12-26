//! The sound of the phone in the car, and who plays: the phone or an app here.
//!
//! The phone may stream at any time, also silence, and while it steers Spotify
//! on this device it names the same song as its own. So only sound that can be
//! heard makes it the player, and only then is it passed on to the media sink.
//! One plays at a time: the phone stops the apps, and an app that starts takes
//! the car back at once.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use carlink_apps::focus::Wishes;
use carlink_apps::waydroid::AndroidHost;
use carlink_core::apps::{MediaSource, PickUp, RepeatMode};
use carlink_core::{
    AudioFormat, CoreEvent, EventBus, LocalAudio, MusicItem, MusicKind, MusicPage, MusicPlayer,
    MusicTarget, NowPlaying, PcmChunk, SeekTo, ServiceError, ServiceResult, Shutdown, ToastLevel,
    VideoPlayer,
};
use carlink_phone::{PhoneKey, PhoneMusic, PhoneMusicState};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::{Instant, MissedTickBehavior};

use crate::hub::Hub;

/// Samples up to this are silence: noise of the codec.
const QUIET: i16 = 64;
/// Sound this long makes the phone the player when nothing else plays, when it
/// says that it plays something else, and when it says nothing (a message
/// tone must not stop the music).
const HEARD_IDLE: Duration = Duration::from_millis(40);
const HEARD_PLAYING: Duration = Duration::from_secs(1);
const HEARD_ANYWAY: Duration = Duration::from_secs(3);
/// A pause in the sound that is longer starts the count again.
const GAP: Duration = Duration::from_secs(1);
/// After this much silence a phone that had to give way may play again.
const REST: Duration = Duration::from_secs(3);
/// Time for the phone to say what it does after it gave way. It is only stopped
/// when it still sounds: it may be steering the app that plays here.
const SETTLE: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(200);
/// First and longest pause before the sound is asked for again.
const RETRY: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(5));
/// After an interruption the phone goes on this much later.
const RESUME_DELAY: Duration = Duration::from_secs(1);
/// After a restart of Spotify: time between two looks at its connection, when the driver
/// is told that it has none, and how much later music may still begin by itself.
const ONLINE_LOOK: Duration = Duration::from_millis(250);
const ONLINE_SOON: Duration = Duration::from_secs(40);
const GO_ON_LIMIT: Duration = Duration::from_secs(600);
/// How often an app is asked to be silent, and how long it gets.
const SILENCE_TRIES: u32 = 3;
const SILENCE_WAIT: Duration = Duration::from_secs(3);

/// What the apps here do.
#[derive(Debug, Clone, Default)]
struct Apps {
    music: bool,
    video: bool,
    /// The song of the music player.
    title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Stay,
    /// The phone plays now; the apps have to stop.
    Take,
    /// It lost the car and still sounds.
    StopPhone,
}

/// Decides who plays.
#[derive(Debug)]
struct Arbiter {
    phone_plays: bool,
    /// Cleared when the phone gives way, until it was silent.
    ready: bool,
    apps_played: bool,
    heard: Duration,
    last_heard: Option<Instant>,
    gave_way: Option<Instant>,
}

impl Default for Arbiter {
    fn default() -> Self {
        Self {
            phone_plays: false,
            ready: true,
            apps_played: false,
            heard: Duration::ZERO,
            last_heard: None,
            gave_way: None,
        }
    }
}

impl Arbiter {
    fn hear(&mut self, now: Instant, length: Duration) {
        if self.silent_for(now, GAP) {
            self.heard = Duration::ZERO;
        }
        self.heard += length;
        self.last_heard = Some(now);
    }

    fn silent_for(&self, now: Instant, time: Duration) -> bool {
        self.last_heard.is_none_or(|at| now >= at + time)
    }

    /// The phone is not the player any more.
    fn give_way(&mut self, now: Instant) {
        if std::mem::take(&mut self.phone_plays) {
            self.ready = false;
            self.heard = Duration::ZERO;
            self.gave_way = Some(now);
        }
    }

    fn step(&mut self, now: Instant, phone: &PhoneMusicState, apps: &Apps, held: bool) -> Step {
        let play = apps.music || apps.video;
        let started = play && !std::mem::replace(&mut self.apps_played, play);
        if !phone.connected {
            *self = Self {
                apps_played: play,
                ..Self::default()
            };
            return Step::Stay;
        }
        if !phone.streaming || self.silent_for(now, REST) {
            self.ready = true;
            self.heard = Duration::ZERO;
        }
        if self.phone_plays {
            if started {
                self.give_way(now);
            } else if !phone.streaming && phone.track.is_none() {
                // Nothing to show and nothing to resume.
                self.phone_plays = false;
            }
            return Step::Stay;
        }
        let title = phone.track.as_ref().map(|t| &t.title);
        let other = title.is_some() && title != apps.title.as_ref();
        if self.gave_way.is_some_and(|at| now >= at + SETTLE) {
            self.gave_way = None;
            if phone.streaming && !self.silent_for(now, GAP) && (other || !apps.music) {
                return Step::StopPhone;
            }
        }
        let needed = if !play {
            HEARD_IDLE
        } else if phone.playing && other {
            HEARD_PLAYING
        } else {
            HEARD_ANYWAY
        };
        if self.ready && !held && phone.streaming && self.heard >= needed {
            self.phone_plays = true;
            self.gave_way = None;
            return Step::Take;
        }
        Step::Stay
    }
}

/// The track of the phone for the car and the screen.
fn shown(phone: &PhoneMusicState, sounds: bool) -> NowPlaying {
    // An app that does not name what it plays leaves the last song there.
    let named = phone
        .track
        .clone()
        .filter(|_| phone.playing || !sounds)
        .unwrap_or_else(|| carlink_phone::PhoneTrack {
            title: "Phone audio".into(),
            ..Default::default()
        });
    NowPlaying {
        source: MediaSource::Phone,
        title: named.title,
        artist: named.artist,
        album: named.album,
        uri: None,
        artist_uri: None,
        album_uri: None,
        shuffle: None,
        repeat: None,
        context_title: None,
        context_uri: None,
        image_url: None,
        duration_ms: named.duration_ms,
        position_ms: named.position_ms,
        playing: phone.playing || sounds,
        volume_pct: None,
        liked: None,
        updated_unix_ms: named.updated_unix_ms,
    }
}

/// The phone as a player beside the apps.
pub struct PhoneSound {
    hub: Arc<Hub>,
    phone: PhoneMusic,
    music: Arc<dyn MusicPlayer>,
    video: Arc<dyn VideoPlayer>,
    android: Arc<dyn AndroidHost>,
    wishes: Wishes,
    events: EventBus,
    arbiter: Mutex<Arbiter>,
    /// Counts the restarts of Spotify.
    restarts: AtomicU64,
    /// What played when Spotify was started anew, until it goes on or the driver wants
    /// something else.
    goes_on: Mutex<Option<PickUp>>,
}

impl PhoneSound {
    pub fn new(
        hub: Arc<Hub>,
        phone: PhoneMusic,
        music: Arc<dyn MusicPlayer>,
        video: Arc<dyn VideoPlayer>,
        android: Arc<dyn AndroidHost>,
        wishes: Wishes,
        events: EventBus,
    ) -> Arc<Self> {
        Arc::new(Self {
            hub,
            phone,
            music,
            video,
            android,
            wishes,
            events,
            arbiter: Mutex::default(),
            restarts: AtomicU64::new(0),
            goes_on: Mutex::default(),
        })
    }

    fn arbiter(&self) -> MutexGuard<'_, Arbiter> {
        self.arbiter.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn plays(&self) -> bool {
        self.arbiter().phone_plays
    }

    fn goes_on(&self) -> MutexGuard<'_, Option<PickUp>> {
        self.goes_on.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Follows Spotify after it was started anew, until it has its connection, and lets
    /// go on what played. Nobody waits for this. After [`GO_ON_LIMIT`] music would come
    /// as a surprise.
    async fn follow_restart(self: Arc<Self>) {
        let number = self.restarts.load(Ordering::SeqCst);
        let wishes = self.wishes.count();
        let began = tokio::time::Instant::now();
        let mut told = false;
        loop {
            tokio::time::sleep(ONLINE_LOOK).await;
            if self.restarts.load(Ordering::SeqCst) != number {
                return;
            }
            // A video, the phone, or silence.
            if self.wishes.count() != wishes || self.plays() {
                self.goes_on().take();
            }
            let waits = began.elapsed();
            if waits > GO_ON_LIMIT {
                self.goes_on().take();
                return;
            }
            if self.music.is_online().await {
                break;
            }
            if !told && waits > ONLINE_SOON {
                told = true;
                let text = "Spotify connects as soon as there is internet";
                self.events.toast(ToastLevel::Info, text);
            }
        }
        self.events
            .toast(ToastLevel::Info, "Spotify is ready again");
        let Some(music) = self.goes_on().take() else {
            return;
        };
        if let Err(e) = self.music.pick_up(music).await {
            tracing::info!(kind = e.kind(), "the music did not go on after the restart");
        }
    }

    /// An app is about to play.
    fn give_way(&self) {
        self.arbiter().give_way(Instant::now());
        self.hub.phone(None);
    }

    fn apps(&self) -> Apps {
        self.hub.read(|s| Apps {
            music: s.local.as_ref().is_some_and(|n| n.playing),
            // A muted preview takes nothing from the phone.
            video: s.video.is_heard(),
            title: s.local.as_ref().map(|n| n.title.clone()),
        })
    }

    fn press(self: &Arc<Self>, key: PhoneKey) {
        let phone = self.phone.clone();
        tokio::spawn(async move {
            if let Err(e) = phone.press(key).await {
                tracing::debug!(?key, error = %e, "the player of the phone did not follow");
            }
        });
    }

    /// Stops the apps, and asks again when one of them goes on.
    fn silence_apps(self: &Arc<Self>) {
        // An app that was paused for a moment does not go on over the phone.
        self.wishes.note();
        // The Spotify app in Android plays without telling anybody here.
        let android = self.android.clone();
        tokio::spawn(async move {
            if android.is_ready().await
                && let Err(e) = android.pause_music().await
            {
                tracing::debug!(kind = e.kind(), "Android's music was not stopped");
            }
        });
        let this = self.clone();
        tokio::spawn(async move {
            for _ in 0..SILENCE_TRIES {
                let apps = this.apps();
                if !this.plays() || !(apps.music || apps.video) {
                    return;
                }
                let music = async {
                    if apps.music {
                        let _ = this.music.pause().await;
                    }
                };
                let video = async {
                    if apps.video {
                        let _ = this.video.pause().await;
                    }
                };
                let both = async { tokio::join!(music, video) };
                let _ = tokio::time::timeout(SILENCE_WAIT, both).await;
                tokio::time::sleep(SILENCE_WAIT).await;
            }
        });
    }

    /// Looks at everybody and acts. Returns whether the phone plays.
    fn turn(self: &Arc<Self>, phone: &PhoneMusicState, held: bool) -> bool {
        let now = Instant::now();
        let apps = self.apps();
        let (step, plays, sounds) = {
            let mut arbiter = self.arbiter();
            let step = arbiter.step(now, phone, &apps, held);
            let sounds = phone.streaming && !arbiter.silent_for(now, GAP);
            (step, arbiter.phone_plays, sounds)
        };
        match step {
            Step::Stay => {}
            Step::Take => {
                tracing::info!("the phone plays in the car");
                self.silence_apps();
            }
            Step::StopPhone => self.press(PhoneKey::Pause),
        }
        self.hub.phone(plays.then(|| shown(phone, sounds)));
        plays
    }

    /// Follows the phone and passes its sound on until shutdown.
    pub async fn run(
        self: Arc<Self>,
        graph: Arc<dyn LocalAudio>,
        sink: String,
        mut events: Receiver<CoreEvent>,
        mut shutdown: Shutdown,
    ) {
        let mut state = self.phone.watch();
        let mut open = true;
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut sound: Option<mpsc::Receiver<PcmChunk>> = None;
        let mut car: Option<mpsc::Sender<PcmChunk>> = None;
        let mut again = (Instant::now(), RETRY.0);
        let (mut interrupted, mut in_call, mut car_sounds) = (false, false, false);
        // Stopped by us for the time of an interruption.
        let mut stopped = false;
        let mut resume_at: Option<Instant> = None;
        loop {
            let mut block = None;
            tokio::select! {
                () = shutdown.wait() => return,
                changed = state.changed(), if open => open = changed.is_ok(),
                event = events.recv() => match event {
                    Ok(CoreEvent::MediaInterrupted(on)) => interrupted = on,
                    Ok(CoreEvent::CarSound(on)) => car_sounds = on,
                    Ok(CoreEvent::Call(call)) => in_call = call.status.is_in_call(),
                    Ok(_) | Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return,
                },
                got = next(&mut sound) => match got {
                    Some(chunk) => block = Some(chunk),
                    None => {
                        sound = None;
                        again.0 = Instant::now() + again.1;
                    }
                },
                _ = tick.tick() => {}
            }
            let phone = state.borrow().clone();
            let held = interrupted || in_call || car_sounds;
            let now = Instant::now();

            if let Some(chunk) = block {
                again.1 = RETRY.0;
                let audible = chunk
                    .samples
                    .iter()
                    .any(|s| s.unsigned_abs() > QUIET as u16);
                if audible {
                    let length = Duration::from_micros(chunk.duration_us());
                    self.arbiter().hear(now, length);
                }
                // The regular look is often enough for a phone that plays.
                let plays = self.plays() || (audible && self.turn(&phone, held));
                if !plays || held {
                    car = None;
                    continue;
                }
                if car.is_none() {
                    car = graph.playback(&sink, AudioFormat::MEDIA).await.ok();
                }
                if let Some(out) = &car
                    && let Err(TrySendError::Closed(_)) = out.try_send(chunk)
                {
                    car = None;
                }
                continue;
            }

            let plays = self.turn(&phone, held);
            if !plays || held || !phone.streaming {
                car = None;
            }
            if !phone.streaming {
                sound = None;
                again = (now, RETRY.0);
            } else if sound.is_none() && now >= again.0 {
                sound = tokio::select! {
                    () = shutdown.wait() => return,
                    opened = open_sound(&graph) => opened,
                };
                if sound.is_none() {
                    again = (Instant::now() + again.1, (again.1 * 2).min(RETRY.1));
                }
            }

            // The phone stops for a call by itself.
            if held {
                resume_at = None;
                if plays && phone.playing && !in_call && !stopped {
                    stopped = true;
                    self.press(PhoneKey::Pause);
                }
            } else if stopped {
                let at = *resume_at.get_or_insert(now + RESUME_DELAY);
                if !plays {
                    stopped = false;
                } else if now >= at {
                    stopped = false;
                    if !phone.playing {
                        self.press(PhoneKey::Play);
                    }
                }
            } else {
                resume_at = None;
            }
        }
    }
}

/// The next block; waits for ever while there is no sound to wait for.
async fn next(sound: &mut Option<mpsc::Receiver<PcmChunk>>) -> Option<PcmChunk> {
    match sound {
        Some(sound) => sound.recv().await,
        None => std::future::pending().await,
    }
}

async fn open_sound(graph: &Arc<dyn LocalAudio>) -> Option<mpsc::Receiver<PcmChunk>> {
    let node = match carlink_phone::music::find_node(graph).await {
        Ok(Some(node)) => node,
        Ok(None) => {
            tracing::debug!("the phone streams, but its sound is not there yet");
            return None;
        }
        Err(e) => {
            tracing::debug!(error = %e, "the sound of the phone was not found");
            return None;
        }
    };
    let opened = graph.capture(&node, AudioFormat::MEDIA).await;
    opened
        .inspect_err(|e| tracing::warn!(error = %e, "the sound of the phone was not opened"))
        .ok()
}

/// The music player of the daemon: Spotify, and the buttons of the phone while
/// that plays.
pub struct EitherMusic(pub Arc<PhoneSound>);

impl EitherMusic {
    fn not_on_the_phone(&self, what: &str) -> ServiceResult<()> {
        if self.0.plays() {
            let text = format!("The phone is playing; {what} on the phone");
            return Err(ServiceError::not_supported(text));
        }
        Ok(())
    }
}

#[async_trait]
impl MusicPlayer for EitherMusic {
    async fn search(
        &self,
        query: &str,
        kinds: &[MusicKind],
        limit: usize,
    ) -> ServiceResult<Vec<MusicItem>> {
        self.0.music.search(query, kinds, limit).await
    }

    async fn play(&self, target: MusicTarget) -> ServiceResult<MusicItem> {
        self.0.goes_on().take();
        self.0.give_way();
        self.0.music.play(target).await
    }

    async fn pause(&self) -> ServiceResult<()> {
        let waited = self.0.goes_on().take().is_some();
        if self.0.plays() {
            return self.0.phone.press(PhoneKey::Pause).await;
        }
        if waited {
            // It is silent already, and stays so. The last song of a start waits as well.
            self.0.wishes.note();
            return Ok(());
        }
        self.0.music.pause().await
    }

    async fn resume(&self) -> ServiceResult<()> {
        if self.0.plays() {
            return self.0.phone.press(PhoneKey::Play).await;
        }
        if self.0.goes_on().is_some() {
            // It will, as soon as it can.
            return Ok(());
        }
        self.0.music.resume().await
    }

    fn is_connected(&self) -> bool {
        self.0.music.is_connected()
    }

    async fn pick_up(&self, music: PickUp) -> ServiceResult<()> {
        self.0.goes_on().take();
        self.not_on_the_phone("go on with other music")?;
        self.0.music.pick_up(music).await
    }

    /// What played goes on by itself.
    async fn restart(&self) -> ServiceResult<Option<PickUp>> {
        let played = self.0.music.restart().await?;
        {
            let mut goes_on = self.0.goes_on();
            // A second restart before the first one was over plays nothing.
            *goes_on = played.or_else(|| goes_on.take());
        }
        self.0.restarts.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(self.0.clone().follow_restart());
        Ok(None)
    }

    async fn is_online(&self) -> bool {
        self.0.music.is_online().await
    }

    async fn next(&self) -> ServiceResult<()> {
        self.0.goes_on().take();
        if self.0.plays() {
            return self.0.phone.press(PhoneKey::Next).await;
        }
        self.0.music.next().await
    }

    async fn previous(&self) -> ServiceResult<()> {
        self.0.goes_on().take();
        if self.0.plays() {
            return self.0.phone.press(PhoneKey::Previous).await;
        }
        self.0.music.previous().await
    }

    async fn seek(&self, to: SeekTo) -> ServiceResult<()> {
        self.not_on_the_phone("move in the song")?;
        self.0.music.seek(to).await
    }

    async fn queue(&self, target: MusicTarget) -> ServiceResult<MusicItem> {
        self.0.music.queue(target).await
    }

    async fn set_volume(&self, percent: u8) -> ServiceResult<()> {
        self.0.music.set_volume(percent).await
    }

    async fn now_playing(&self) -> ServiceResult<Option<NowPlaying>> {
        if let Some(now) = self.0.hub.read(|s| s.phone.clone()) {
            return Ok(Some(now));
        }
        self.0.music.now_playing().await
    }

    async fn set_liked(&self, liked: bool) -> ServiceResult<()> {
        self.not_on_the_phone("like the song")?;
        self.0.music.set_liked(liked).await
    }

    async fn set_shuffle(&self, on: bool) -> ServiceResult<()> {
        self.0.music.set_shuffle(on).await
    }

    async fn set_repeat(&self, mode: RepeatMode) -> ServiceResult<()> {
        self.0.music.set_repeat(mode).await
    }

    async fn browse(&self, uri: &str) -> ServiceResult<MusicPage> {
        self.0.music.browse(uri).await
    }

    async fn radio(&self, uri: &str) -> ServiceResult<()> {
        self.0.goes_on().take();
        self.0.give_way();
        self.0.music.radio(uri).await
    }

    async fn picture(&self, url: &str) -> ServiceResult<Vec<u8>> {
        self.0.music.picture(url).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use carlink_apps::app_link::LinkToken;
    use carlink_apps::waydroid::{AndroidKey, CompanionStart};
    use carlink_core::services::AudioNode;
    use carlink_core::{EventBus, ShutdownHandle};
    use carlink_phone::PhoneTrack;

    fn phone(title: &str) -> PhoneMusicState {
        PhoneMusicState {
            connected: true,
            streaming: true,
            playing: true,
            track: Some(PhoneTrack {
                title: title.into(),
                ..PhoneTrack::default()
            }),
        }
    }

    fn spotify(title: &str, playing: bool) -> Apps {
        Apps {
            music: playing,
            video: false,
            title: Some(title.into()),
        }
    }

    /// Plays 100 ms blocks from `from` to `until` (ms) and collects what happens.
    fn play(
        a: &mut Arbiter,
        start: Instant,
        (from, until): (u64, u64),
        audible: bool,
        phone: &PhoneMusicState,
        apps: &Apps,
    ) -> Vec<(u64, Step)> {
        let mut out = Vec::new();
        for ms in (from..until).step_by(100) {
            let now = start + Duration::from_millis(ms);
            if audible {
                a.hear(now, Duration::from_millis(100));
            }
            match a.step(now, phone, apps, false) {
                Step::Stay => {}
                step => out.push((ms, step)),
            }
        }
        out
    }

    #[test]
    fn sound_makes_the_phone_the_player_and_silence_never_does() {
        let start = Instant::now();
        let mut a = Arbiter::default();
        let quiet = play(
            &mut a,
            start,
            (0, 9_000),
            false,
            &phone("A"),
            &Apps::default(),
        );
        assert!(quiet.is_empty() && !a.phone_plays);
        let heard = play(
            &mut a,
            start,
            (9_000, 9_500),
            true,
            &phone("A"),
            &Apps::default(),
        );
        assert_eq!(heard, [(9_000, Step::Take)]);
    }

    #[test]
    fn a_phone_that_steers_spotify_here_does_not_stop_it() {
        let start = Instant::now();
        let mut a = Arbiter::default();
        let here = spotify("A", true);
        assert!(play(&mut a, start, (0, 60_000), false, &phone("A"), &here).is_empty());
        // A short tone is not music either.
        assert!(play(&mut a, start, (60_000, 62_000), true, &phone("A"), &here).is_empty());
        // Something else on the phone is.
        let mut a = Arbiter::default();
        let heard = play(&mut a, start, (0, 1_500), true, &phone("B"), &here);
        assert_eq!(heard, [(900, Step::Take)]);
    }

    #[test]
    fn an_app_that_starts_takes_the_car_and_the_phone_is_stopped_only_if_it_goes_on() {
        let start = Instant::now();
        // The song moves from the phone to this device: the phone falls silent.
        // A pause now would stop the song here.
        let mut a = Arbiter::default();
        play(
            &mut a,
            start,
            (0, 1_000),
            true,
            &phone("A"),
            &Apps::default(),
        );
        assert!(a.phone_plays);
        let here = spotify("A", true);
        assert!(play(&mut a, start, (1_000, 9_000), false, &phone("A"), &here).is_empty());
        assert!(!a.phone_plays);

        // A video on the phone goes on: it is stopped, and cannot come back
        // before it was silent.
        let mut a = Arbiter::default();
        play(
            &mut a,
            start,
            (0, 1_000),
            true,
            &phone("B"),
            &Apps::default(),
        );
        let steps = play(&mut a, start, (1_000, 20_000), true, &phone("B"), &here);
        assert_eq!(steps, [(3_000, Step::StopPhone)]);
        assert!(play(&mut a, start, (20_000, 24_000), false, &phone("B"), &here).is_empty());
        let steps = play(&mut a, start, (24_000, 26_000), true, &phone("C"), &here);
        assert_eq!(steps, [(24_900, Step::Take)]);
    }

    #[test]
    fn a_paused_phone_stays_the_player_until_it_is_gone() {
        let start = Instant::now();
        let mut a = Arbiter::default();
        play(
            &mut a,
            start,
            (0, 1_000),
            true,
            &phone("A"),
            &Apps::default(),
        );
        let mut paused = phone("A");
        (paused.playing, paused.streaming) = (false, false);
        play(
            &mut a,
            start,
            (1_000, 60_000),
            false,
            &paused,
            &Apps::default(),
        );
        assert!(a.phone_plays, "the play button resumes it");
        let gone = PhoneMusicState::default();
        play(
            &mut a,
            start,
            (60_000, 60_100),
            false,
            &gone,
            &Apps::default(),
        );
        assert!(!a.phone_plays);
    }

    #[test]
    fn sound_without_a_name_does_not_show_the_last_song() {
        let mut state = phone("Old song");
        state.playing = false;
        let now = shown(&state, true);
        assert_eq!((now.title.as_str(), now.playing), ("Phone audio", true));
        let now = shown(&state, false);
        assert_eq!((now.title.as_str(), now.playing), ("Old song", false));
    }

    /// Remembers whether its music was stopped.
    #[derive(Debug, Default)]
    struct FakeAndroid(AtomicBool);

    #[async_trait]
    impl AndroidHost for FakeAndroid {
        async fn is_ready(&self) -> bool {
            true
        }
        async fn launch(&self, _: &str) -> ServiceResult<()> {
            Ok(())
        }
        async fn force_stop(&self, _: &str) -> ServiceResult<()> {
            Ok(())
        }
        async fn fire_intent(&self, _: carlink_core::NavApp, _: &str) -> ServiceResult<()> {
            Ok(())
        }
        async fn type_text(&self, _: &str) -> ServiceResult<()> {
            Ok(())
        }
        async fn press(&self, _: AndroidKey) -> ServiceResult<()> {
            Ok(())
        }
        async fn set_location(
            &self,
            _: carlink_core::nav::GeoPoint,
            _: f64,
        ) -> ServiceResult<String> {
            Ok(String::new())
        }
        async fn companion_installed(&self) -> ServiceResult<bool> {
            Ok(false)
        }
        async fn start_companion(
            &self,
            _: Ipv4Addr,
            _: Option<&LinkToken>,
        ) -> ServiceResult<CompanionStart> {
            Ok(CompanionStart::Started)
        }
        async fn pause_music(&self) -> ServiceResult<bool> {
            self.0.store(true, Ordering::SeqCst);
            Ok(true)
        }
    }

    /// The node of the phone, and what reaches the media sink.
    struct Graph {
        phone: Mutex<Option<mpsc::Receiver<PcmChunk>>>,
        car: mpsc::Sender<PcmChunk>,
    }

    #[async_trait]
    impl LocalAudio for Graph {
        async fn capture(
            &self,
            node: &str,
            _: AudioFormat,
        ) -> ServiceResult<mpsc::Receiver<PcmChunk>> {
            assert_eq!(node, "bluez_input.x");
            let gone = || ServiceError::unavailable("captured already");
            self.phone.lock().unwrap().take().ok_or_else(gone)
        }
        async fn playback(
            &self,
            node: &str,
            _: AudioFormat,
        ) -> ServiceResult<mpsc::Sender<PcmChunk>> {
            assert_eq!(node, "carlink_media");
            Ok(self.car.clone())
        }
        async fn find_nodes(&self, _: &str) -> ServiceResult<Vec<String>> {
            Ok(Vec::new())
        }
        async fn find_nodes_by_property(&self, _: &str, _: &str) -> ServiceResult<Vec<AudioNode>> {
            Ok(vec![AudioNode {
                name: "bluez_input.x".into(),
                media_class: "Stream/Output/Audio".into(),
            }])
        }
    }

    async fn next<T>(keys: &mut mpsc::Receiver<T>) -> T {
        let key = tokio::time::timeout(Duration::from_secs(5), keys.recv());
        key.await.expect("the phone is asked").unwrap()
    }

    /// Spotify that was started anew: offline until the test says otherwise.
    struct Anew {
        online: AtomicBool,
        played: Mutex<Option<PickUp>>,
        done: Mutex<Vec<String>>,
    }

    impl Anew {
        fn note(&self, what: impl Into<String>) -> ServiceResult<()> {
            self.done.lock().unwrap().push(what.into());
            Ok(())
        }
        fn done(&self) -> Vec<String> {
            self.done.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl MusicPlayer for Anew {
        async fn search(
            &self,
            _: &str,
            _: &[MusicKind],
            _: usize,
        ) -> ServiceResult<Vec<MusicItem>> {
            Ok(Vec::new())
        }
        async fn play(&self, _: MusicTarget) -> ServiceResult<MusicItem> {
            Err(ServiceError::unavailable("Spotify is not connected"))
        }
        async fn pause(&self) -> ServiceResult<()> {
            self.note("pause")
        }
        async fn resume(&self) -> ServiceResult<()> {
            self.note("resume")
        }
        async fn pick_up(&self, music: PickUp) -> ServiceResult<()> {
            self.note(music.uri.unwrap_or_default())
        }
        async fn restart(&self) -> ServiceResult<Option<PickUp>> {
            Ok(self.played.lock().unwrap().take())
        }
        async fn is_online(&self) -> bool {
            self.online.load(Ordering::SeqCst)
        }
        async fn set_liked(&self, _: bool) -> ServiceResult<()> {
            Ok(())
        }
        async fn next(&self) -> ServiceResult<()> {
            self.note("next")
        }
        async fn previous(&self) -> ServiceResult<()> {
            self.note("previous")
        }
        async fn seek(&self, _: SeekTo) -> ServiceResult<()> {
            Ok(())
        }
        async fn queue(&self, _: MusicTarget) -> ServiceResult<MusicItem> {
            Err(ServiceError::unavailable("Spotify is not connected"))
        }
        async fn set_volume(&self, _: u8) -> ServiceResult<()> {
            Ok(())
        }
        async fn now_playing(&self) -> ServiceResult<Option<NowPlaying>> {
            Ok(None)
        }
    }

    /// A player that was playing, its restart asked for, and the messages about it.
    async fn restarted(
        dir: &std::path::Path,
    ) -> (EitherMusic, Arc<Anew>, Wishes, Receiver<CoreEvent>) {
        let (to, _stop) = crate::ipc::tests::services(dir).await;
        let spotify = Arc::new(Anew {
            online: AtomicBool::new(false),
            played: Mutex::new(Some(PickUp {
                uri: Some("song".into()),
                ..PickUp::default()
            })),
            done: Mutex::default(),
        });
        let (wishes, events) = (Wishes::default(), EventBus::default());
        let seen = events.subscribe();
        let music = EitherMusic(PhoneSound::new(
            Hub::new(20),
            PhoneMusic::channel().0,
            spotify.clone(),
            to.video.clone(),
            Arc::new(FakeAndroid::default()),
            wishes.clone(),
            events,
        ));
        // From here on no real time passes.
        tokio::time::pause();
        let asked = tokio::time::Instant::now();
        music.restart().await.unwrap();
        assert!(asked.elapsed() < Duration::from_millis(1), "nobody waits");
        (music, spotify, wishes, seen)
    }

    #[tokio::test]
    async fn music_goes_on_when_spotify_is_back_however_late_the_internet_comes() {
        let dir = tempfile::tempdir().unwrap();
        let (music, spotify, _, mut seen) = restarted(dir.path()).await;
        tokio::time::sleep(Duration::from_secs(90)).await;
        assert!(spotify.done().is_empty());
        let told = |seen: &mut Receiver<CoreEvent>| {
            let all = std::iter::from_fn(|| seen.try_recv().ok());
            let texts = all.filter_map(|event| match event {
                CoreEvent::Toast { text, .. } => Some(text),
                _ => None,
            });
            texts.collect::<Vec<_>>()
        };
        let early = told(&mut seen);
        assert!(early.len() == 1 && early[0].contains("internet"));
        // Play means the same as waiting. Another restart forgets nothing.
        music.resume().await.unwrap();
        music.restart().await.unwrap();
        spotify.online.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(spotify.done(), ["song"]);
        assert_eq!(told(&mut seen), ["Spotify is ready again"], "once");
    }

    #[tokio::test]
    async fn what_the_driver_wants_meanwhile_is_done_at_once_and_counts() {
        for wish in ["pause", "next", "play", "video"] {
            let dir = tempfile::tempdir().unwrap();
            let (music, spotify, wishes, _seen) = restarted(dir.path()).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
            let asked = tokio::time::Instant::now();
            match wish {
                "pause" => music.pause().await.unwrap(),
                "next" => music.next().await.unwrap(),
                "play" => {
                    let uri = "spotify:track:other".into();
                    assert!(music.play(MusicTarget::Uri { uri }).await.is_err());
                }
                _ => wishes.note(),
            }
            assert!(asked.elapsed() < Duration::from_millis(1), "{wish}");
            spotify.online.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert!(!spotify.done().contains(&"song".to_owned()), "{wish}");
            tokio::time::resume();
        }
        // Music after a long time would be a surprise.
        let dir = tempfile::tempdir().unwrap();
        let (_music, spotify, _, _seen) = restarted(dir.path()).await;
        tokio::time::sleep(GO_ON_LIMIT * 2).await;
        spotify.online.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(spotify.done().is_empty());
    }

    #[tokio::test]
    async fn only_a_video_that_is_heard_takes_the_car_from_the_phone() {
        let dir = tempfile::tempdir().unwrap();
        let (to, _stop) = crate::ipc::tests::services(dir.path()).await;
        let hub = Hub::new(20);
        let sound = PhoneSound::new(
            hub.clone(),
            PhoneMusic::channel().0,
            to.music.clone(),
            to.video.clone(),
            Arc::new(FakeAndroid::default()),
            Wishes::default(),
            EventBus::default(),
        );
        sound.arbiter().phone_plays = true;
        for (muted, volume, phone_plays) in
            [(true, 100, true), (false, 0, true), (false, 50, false)]
        {
            hub.on_core(CoreEvent::Video(carlink_core::apps::VideoStatus {
                open: true,
                playing: true,
                muted,
                volume_pct: Some(volume),
                ..Default::default()
            }));
            assert_eq!(sound.turn(&phone("A"), false), phone_plays);
        }
    }

    #[tokio::test]
    async fn the_phone_is_heard_steered_and_silenced_for_the_assistant() {
        let dir = tempfile::tempdir().unwrap();
        let (to, _stop_apps) = crate::ipc::tests::services(dir.path()).await;
        let (phone_music, state, mut keys) = PhoneMusic::channel();
        let hub = Hub::new(20);
        let android = Arc::new(FakeAndroid::default());
        let wishes = Wishes::default();
        let sound = PhoneSound::new(
            hub.clone(),
            phone_music,
            to.music.clone(),
            to.video.clone(),
            android.clone(),
            wishes.clone(),
            EventBus::default(),
        );
        let (phone_tx, phone_rx) = mpsc::channel(4);
        let (car, mut heard) = mpsc::channel(64);
        let graph = Arc::new(Graph {
            phone: Mutex::new(Some(phone_rx)),
            car,
        });
        let events = EventBus::default();
        let (stop, shutdown) = ShutdownHandle::new();
        let run = sound
            .clone()
            .run(graph, "carlink_media".into(), events.subscribe(), shutdown);
        let task = tokio::spawn(run);

        state.send_replace(phone("Song"));
        let chunk = |sample| PcmChunk::new(AudioFormat::MEDIA, vec![sample; 960]);
        for _ in 0..8 {
            phone_tx.send(chunk(900)).await.unwrap();
        }
        let first = heard.recv().await.unwrap();
        assert_eq!(first.samples[0], 900);
        let now = hub.read(|s| s.now.clone()).unwrap();
        assert_eq!(
            (now.source, now.title.as_str()),
            (MediaSource::Phone, "Song")
        );

        // The Spotify app in Android was stopped.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !android.0.load(Ordering::SeqCst) || wishes.count() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        // The buttons go to the phone.
        let music = EitherMusic(sound.clone());
        let pressed = tokio::spawn(async move { music.next().await });
        let (key, reply) = next(&mut keys).await;
        assert_eq!(key, PhoneKey::Next);
        reply.send(Ok(())).unwrap();
        pressed.await.unwrap().unwrap();

        // The assistant speaks, then the car plays its radio: the phone is stopped
        // each time, and goes on after it.
        for event in [CoreEvent::MediaInterrupted, CoreEvent::CarSound] {
            state.send_replace(phone("Song"));
            events.publish(event(true));
            let (key, reply) = next(&mut keys).await;
            assert_eq!(key, PhoneKey::Pause);
            reply.send(Ok(())).unwrap();
            let mut paused = phone("Song");
            paused.playing = false;
            state.send_replace(paused);
            events.publish(event(false));
            let (key, _) = next(&mut keys).await;
            assert_eq!(key, PhoneKey::Play);
        }

        // An app takes the car: what it plays is shown again.
        sound.give_way();
        assert!(hub.read(|s| s.now.is_none()));
        stop.trigger();
        task.await.unwrap();
    }
}
