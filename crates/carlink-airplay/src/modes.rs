//! CarPlay modes: resources (MainScreen, MainAudio) and app states (speech,
//! phone call, turn-by-turn). The phone is the arbiter (spec 03 §9): the car
//! asks with `changeModes`, we decide and announce the result with
//! `modesChanged`. This module is the only producer of `modesChanged` bodies.

use carlink_core::config::link::VoiceButtonConfig;
use carlink_core::media::AudioStreamKind;
use std::collections::BTreeMap;

use crate::bplist::Value;

/// Who holds a resource or app state (spec 03 §9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entity {
    /// Nobody (app states only).
    None,
    /// The controller: us.
    Controller,
    /// The accessory: the car.
    Accessory,
}

impl Entity {
    /// Wire value.
    pub const fn wire(self) -> i64 {
        match self {
            Self::None => 0,
            Self::Controller => 1,
            Self::Accessory => 2,
        }
    }

    /// From a wire value; unknown values give `None`.
    pub const fn from_wire(v: i64) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Controller),
            2 => Some(Self::Accessory),
            _ => None,
        }
    }
}

/// Speech mode (spec 03 §9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechMode {
    /// -1: no recognition, no speaking.
    None,
    /// 1: our reply is playing.
    Speaking,
    /// 2: we listen to the microphone.
    RecognizingSpeech,
}

impl SpeechMode {
    /// Wire value.
    pub const fn wire(self) -> i64 {
        match self {
            Self::None => -1,
            Self::Speaking => 1,
            Self::RecognizingSpeech => 2,
        }
    }
}

/// Entity pair of one resource (`entity` and `permanentEntity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resource {
    /// Current owner.
    pub entity: Entity,
    /// Owner once borrows end.
    pub permanent: Entity,
}

impl Resource {
    /// Owned by us, permanently.
    pub const CONTROLLER: Self = Self {
        entity: Entity::Controller,
        permanent: Entity::Controller,
    };
}

/// The full modes table: what we announce in `modesChanged`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModesState {
    /// MainScreen (resourceID 1).
    pub screen: Resource,
    /// MainAudio (resourceID 2).
    pub audio: Resource,
    /// appStateID 2.
    pub phone_call: Entity,
    /// appStateID 3.
    pub turn_by_turn: Entity,
    /// appStateID 1.
    pub speech: Entity,
    /// `speechMode` of appStateID 1.
    pub speech_mode: SpeechMode,
}

impl Default for ModesState {
    fn default() -> Self {
        Self {
            screen: Resource::CONTROLLER,
            audio: Resource::CONTROLLER,
            phone_call: Entity::None,
            turn_by_turn: Entity::None,
            speech: Entity::None,
            speech_mode: SpeechMode::None,
        }
    }
}

impl ModesState {
    /// The `modesChanged` params dictionary for this state (spec 03 §9.2, spec 07 §4.3).
    pub fn to_modes_changed(&self) -> Value {
        let resource = |id: i64, r: Resource| {
            Value::dict([
                ("resourceID", Value::Int(id)),
                ("entity", Value::Int(r.entity.wire())),
                ("permanentEntity", Value::Int(r.permanent.wire())),
            ])
        };
        let app = |id: i64, e: Entity| {
            Value::dict([
                ("appStateID", Value::Int(id)),
                ("entity", Value::Int(e.wire())),
            ])
        };
        let speech = Value::dict([
            ("appStateID", Value::Int(1)),
            ("entity", Value::Int(self.speech.wire())),
            ("speechMode", Value::Int(self.speech_mode.wire())),
        ]);
        Value::dict([
            (
                "resources",
                Value::Array(vec![resource(1, self.screen), resource(2, self.audio)]),
            ),
            (
                "appStates",
                Value::Array(vec![
                    app(2, self.phone_call),
                    app(3, self.turn_by_turn),
                    speech,
                ]),
            ),
        ])
    }

    /// The full `modesChanged` command envelope.
    pub fn command(&self) -> Value {
        Value::dict([
            ("type", Value::text("modesChanged")),
            ("params", self.to_modes_changed()),
        ])
    }
}

/// What a car `changeModes` did to us, for the session to act on.
#[derive(Debug, Clone, PartialEq)]
pub struct ChangeOutcome {
    /// Reply body (`status` and the resulting state, spec 03 §9.3).
    pub reply: Value,
    /// The car now owns MainAudio: no type-100 SETUP until it gives it back.
    pub audio_taken_by_car: bool,
    /// The car now owns MainScreen: stop sending frames.
    pub screen_taken_by_car: bool,
    /// The state changed, so a fresh `modesChanged` must follow the reply.
    pub changed: bool,
}

/// Owner of the modes table. Only this type builds `modesChanged` bodies.
#[derive(Debug)]
pub struct ModesArbiter {
    state: ModesState,
    single_speech_mode: bool,
    /// MainAudio ownership before the current voice turn, restored when it ends.
    pre_turn_audio: Option<Resource>,
    /// MainAudio ownership before our telephony stream, restored when it ends.
    pre_call_audio: Option<Resource>,
}

impl ModesArbiter {
    /// A fresh table: we own both resources. `single_speech_mode` keeps
    /// `speechMode` 2 for the whole turn (spec 07 §4.3).
    pub fn new(single_speech_mode: bool) -> Self {
        Self {
            state: ModesState::default(),
            single_speech_mode,
            pre_turn_audio: None,
            pre_call_audio: None,
        }
    }

    /// Settings from `[carplay.voice]`.
    pub fn from_config(cfg: &VoiceButtonConfig) -> Self {
        Self::new(cfg.single_speech_mode)
    }

    /// The current table.
    pub fn state(&self) -> ModesState {
        self.state
    }

    /// The `modesChanged` envelope for the current table.
    pub fn modes_changed(&self) -> Value {
        self.state.command()
    }

    /// `true` when the car currently holds MainAudio: no audio SETUP is allowed.
    pub fn audio_held_by_car(&self) -> bool {
        self.state.audio.entity == Entity::Accessory
    }

    /// `true` when the car plays its own sound, also while a voice turn or a call
    /// of ours borrows MainAudio from it.
    pub fn sound_is_cars(&self) -> bool {
        let lent = [self.pre_turn_audio, self.pre_call_audio];
        self.audio_held_by_car()
            || lent
                .iter()
                .flatten()
                .any(|before| before.entity == Entity::Accessory)
    }

    /// `true` when the car currently holds MainScreen.
    pub fn screen_held_by_car(&self) -> bool {
        self.state.screen.entity == Entity::Accessory
    }

    /// Applies the car's `changeModes` params (spec 03 §9.3) and returns the reply.
    pub fn on_change_modes(&mut self, params: &Value) -> ChangeOutcome {
        let before = self.state;
        if let Some(list) = params.dict_array("resources") {
            for item in list {
                let (Some(id), Some(kind)) =
                    (item.dict_i64("resourceID"), item.dict_i64("transferType"))
                else {
                    continue;
                };
                let slot = match id {
                    1 => &mut self.state.screen,
                    2 => {
                        // The car moved MainAudio during a voice turn: the end of
                        // the turn must report the car's state, not restore ours
                        // (spec 07 §7.3 Closing step 4).
                        self.pre_turn_audio = None;
                        self.pre_call_audio = None;
                        &mut self.state.audio
                    }
                    _ => continue,
                };
                apply_transfer(slot, kind);
            }
        }
        if let Some(list) = params.dict_array("appStates") {
            for item in list {
                let Some(id) = item.dict_i64("appStateID") else {
                    continue;
                };
                let state_flag = item.dict_bool("state");
                match id {
                    2 => match state_flag {
                        Some(true) => self.state.phone_call = Entity::Accessory,
                        Some(false) => self.state.phone_call = Entity::None,
                        None => {}
                    },
                    3 => match state_flag {
                        Some(true) => self.state.turn_by_turn = Entity::Accessory,
                        Some(false) => self.state.turn_by_turn = Entity::None,
                        None => {}
                    },
                    1 => {
                        if let Some(mode) = item.dict_i64("speechMode") {
                            match mode {
                                1 => {
                                    self.state.speech = Entity::Accessory;
                                    self.state.speech_mode = SpeechMode::Speaking;
                                }
                                2 => {
                                    self.state.speech = Entity::Accessory;
                                    self.state.speech_mode = SpeechMode::RecognizingSpeech;
                                }
                                _ => {
                                    self.state.speech = Entity::None;
                                    self.state.speech_mode = SpeechMode::None;
                                }
                            }
                        } else if state_flag == Some(false) {
                            self.state.speech = Entity::None;
                            self.state.speech_mode = SpeechMode::None;
                        }
                    }
                    _ => {}
                }
            }
        }
        ChangeOutcome {
            reply: reply_body(&self.state),
            audio_taken_by_car: self.audio_held_by_car(),
            screen_taken_by_car: self.screen_held_by_car(),
            changed: before != self.state,
        }
    }

    /// The transfer type the car asks for MainAudio, for the log.
    pub fn audio_transfer(params: &Value) -> Option<i64> {
        let resources = params.dict_array("resources")?;
        let mut audio = resources.iter().rev();
        audio
            .find(|r| r.dict_i64("resourceID") == Some(2))?
            .dict_i64("transferType")
    }

    /// `true` when the params mention a resource or an app state, so a fresh
    /// `modesChanged` must follow the reply (spec 03 §9.3).
    pub fn mentions_state(params: &Value) -> bool {
        params
            .dict_array("resources")
            .is_some_and(|l| !l.is_empty())
            || params
                .dict_array("appStates")
                .is_some_and(|l| !l.is_empty())
    }

    /// `true` while a voice turn holds the speech app state.
    pub fn voice_turn_active(&self) -> bool {
        self.state.speech == Entity::Controller
    }

    /// `true` while we announce a phone call of our own.
    pub fn phone_call_active(&self) -> bool {
        self.state.phone_call == Entity::Controller
    }

    /// Starts a voice turn: MainAudio goes to us, speech goes to recognition.
    /// Returns the `modesChanged` to send before the speech SETUP (spec 07 §4.3).
    pub fn begin_voice_turn(&mut self) -> Value {
        self.pre_turn_audio = Some(self.state.audio);
        self.state.audio = Resource {
            entity: Entity::Controller,
            permanent: self.state.audio.permanent,
        };
        self.state.speech = Entity::Controller;
        self.state.speech_mode = SpeechMode::RecognizingSpeech;
        self.state.command()
    }

    /// Our reply is playing (speaking), or back to listening. With
    /// `single_speech_mode` only the listening mode is ever announced.
    pub fn set_speaking(&mut self, speaking: bool) -> Option<Value> {
        let mode = if speaking && !self.single_speech_mode {
            SpeechMode::Speaking
        } else {
            SpeechMode::RecognizingSpeech
        };
        if self.state.speech_mode == mode {
            return None;
        }
        self.state.speech_mode = mode;
        Some(self.state.command())
    }

    /// Ends the voice turn: speech goes idle and MainAudio returns to its
    /// pre-turn entity. Returns the `modesChanged` to send before SETUP media.
    pub fn end_voice_turn(&mut self) -> Value {
        if let Some(pre) = self.pre_turn_audio.take() {
            self.state.audio.entity = pre.entity;
            self.state.audio.permanent = pre.permanent;
        }
        self.state.speech = Entity::None;
        self.state.speech_mode = SpeechMode::None;
        self.state.command()
    }

    /// Phone call started on the Pi: phoneCall owned by us.
    pub fn begin_phone_call(&mut self) -> Value {
        self.state.phone_call = Entity::Controller;
        self.state.command()
    }

    /// Phone call ended.
    pub fn end_phone_call(&mut self) -> Value {
        self.state.phone_call = Entity::None;
        self.state.command()
    }

    /// The telephony stream is about to open: phoneCall and MainAudio go to us
    /// (the permanent owner of MainAudio is unchanged, as for a voice turn).
    pub fn begin_call_audio(&mut self) -> Value {
        if self.pre_call_audio.is_none() {
            self.pre_call_audio = Some(self.state.audio);
        }
        self.state.audio.entity = Entity::Controller;
        self.state.phone_call = Entity::Controller;
        self.state.command()
    }

    /// The telephony stream closed: MainAudio returns to its previous entity.
    /// `call_still_active` keeps the phoneCall app state (the call goes on
    /// without our stream).
    pub fn end_call_audio(&mut self, call_still_active: bool) -> Value {
        if let Some(pre) = self.pre_call_audio.take() {
            self.state.audio = pre;
        }
        self.state.phone_call = if call_still_active {
            Entity::Controller
        } else {
            Entity::None
        };
        self.state.command()
    }

    /// Turn-by-turn guidance on or off (our navigation app).
    pub fn set_turn_by_turn(&mut self, active: bool) -> Value {
        self.state.turn_by_turn = if active {
            Entity::Controller
        } else {
            Entity::None
        };
        self.state.command()
    }

    /// Takes MainScreen back from the car (`requestUI`, spec 03 §9.5). `None`
    /// when we already own it.
    pub fn take_screen_back(&mut self) -> Option<Value> {
        if self.state.screen == Resource::CONTROLLER {
            return None;
        }
        self.state.screen = Resource::CONTROLLER;
        Some(self.state.command())
    }

    /// Gives MainScreen to the car permanently (spec 03 §8.5).
    pub fn give_screen_to_car(&mut self) -> Value {
        self.state.screen = Resource {
            entity: Entity::Accessory,
            permanent: Entity::Accessory,
        };
        self.state.command()
    }

    /// Session end: both resources go to the car and every app state of ours
    /// is cleared (the final `modesChanged` of spec 03 §7.5).
    pub fn release_all(&mut self) -> Value {
        let car = Resource {
            entity: Entity::Accessory,
            permanent: Entity::Accessory,
        };
        self.state.screen = car;
        self.state.audio = car;
        self.state.phone_call = Entity::None;
        self.state.turn_by_turn = Entity::None;
        self.state.speech = Entity::None;
        self.state.speech_mode = SpeechMode::None;
        self.pre_turn_audio = None;
        self.pre_call_audio = None;
        self.state.command()
    }

    /// Whether an audio stream of this kind may be set up now (spec 03 §9.4).
    pub fn may_open_audio(&self, kind: AudioStreamKind) -> bool {
        match kind {
            AudioStreamKind::NavPrompt => true,
            _ => !self.audio_held_by_car(),
        }
    }
}

/// Applies one resource transfer request from the car (spec 03 §9.3 table).
fn apply_transfer(slot: &mut Resource, transfer_type: i64) {
    match transfer_type {
        // Take: the car claims it.
        1 => {
            slot.entity = Entity::Accessory;
            slot.permanent = Entity::Accessory;
        }
        // Untake: we claim what the car gave up.
        2 => {
            slot.entity = Entity::Controller;
            slot.permanent = Entity::Controller;
        }
        // Borrow: the car borrows; permanent owner unchanged.
        3 => slot.entity = Entity::Accessory,
        // Unborrow: back to the permanent owner.
        4 => slot.entity = slot.permanent,
        _ => {}
    }
}

/// `{status, params: {resources, appStates}}` as the car expects it.
fn reply_body(state: &ModesState) -> Value {
    let modes = state.to_modes_changed();
    let mut map: BTreeMap<String, Value> = BTreeMap::new();
    map.insert("status".into(), Value::Int(0));
    map.insert("params".into(), modes);
    Value::Dict(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plist(v: &Value) -> Vec<u8> {
        crate::bplist::encode(v).expect("encode")
    }

    #[test]
    fn initial_modes_exact_dictionary() {
        let arb = ModesArbiter::new(false);
        let expected = Value::dict([
            ("type", Value::text("modesChanged")),
            (
                "params",
                Value::dict([
                    (
                        "resources",
                        Value::Array(vec![
                            Value::dict([
                                ("resourceID", Value::Int(1)),
                                ("entity", Value::Int(1)),
                                ("permanentEntity", Value::Int(1)),
                            ]),
                            Value::dict([
                                ("resourceID", Value::Int(2)),
                                ("entity", Value::Int(1)),
                                ("permanentEntity", Value::Int(1)),
                            ]),
                        ]),
                    ),
                    (
                        "appStates",
                        Value::Array(vec![
                            Value::dict([("appStateID", Value::Int(2)), ("entity", Value::Int(0))]),
                            Value::dict([("appStateID", Value::Int(3)), ("entity", Value::Int(0))]),
                            Value::dict([
                                ("appStateID", Value::Int(1)),
                                ("entity", Value::Int(0)),
                                ("speechMode", Value::Int(-1)),
                            ]),
                        ]),
                    ),
                ]),
            ),
        ]);
        assert_eq!(arb.modes_changed(), expected);
        assert_eq!(plist(&arb.modes_changed()), plist(&expected));
    }

    #[test]
    fn voice_turn_open_and_close_bodies() {
        let mut arb = ModesArbiter::new(false);
        let open = arb.begin_voice_turn();
        let params = open.get("params").expect("params");
        let resources = params.dict_array("resources").expect("resources");
        assert_eq!(resources[1].dict_i64("entity"), Some(1));
        assert_eq!(resources[1].dict_i64("permanentEntity"), Some(1));
        let speech = &params.dict_array("appStates").expect("apps")[2];
        assert_eq!(speech.dict_i64("entity"), Some(1));
        assert_eq!(speech.dict_i64("speechMode"), Some(2));
        assert!(!arb.audio_held_by_car());

        let close = arb.end_voice_turn();
        let params = close.get("params").expect("params");
        let resources = params.dict_array("resources").expect("resources");
        assert_eq!(resources[1].dict_i64("entity"), Some(1));
        let speech = &params.dict_array("appStates").expect("apps")[2];
        assert_eq!(speech.dict_i64("entity"), Some(0));
        assert_eq!(speech.dict_i64("speechMode"), Some(-1));
    }

    #[test]
    fn voice_turn_restores_car_owned_audio() {
        let mut arb = ModesArbiter::new(false);
        arb.on_change_modes(&Value::dict([(
            "resources",
            Value::Array(vec![Value::dict([
                ("resourceID", Value::Int(2)),
                ("transferType", Value::Int(1)),
            ])]),
        )]));
        assert!(arb.audio_held_by_car());
        let open = arb.begin_voice_turn();
        assert!(!arb.audio_held_by_car(), "we took audio for the turn");
        assert_eq!(
            open.get("params")
                .and_then(|p| p.dict_array("resources"))
                .map(|r| r[1].dict_i64("permanentEntity")),
            Some(Some(2))
        );
        arb.end_voice_turn();
        assert!(
            arb.audio_held_by_car(),
            "car ownership restored after the turn"
        );
    }

    #[test]
    fn speech_mode_switches_unless_single_mode() {
        let mut arb = ModesArbiter::new(false);
        arb.begin_voice_turn();
        assert!(arb.set_speaking(true).is_some());
        assert_eq!(arb.set_speaking(true), None);
        let mut single = ModesArbiter::new(true);
        single.begin_voice_turn();
        assert_eq!(single.set_speaking(true), None, "single mode stays on 2");
    }

    #[test]
    fn phone_call_start_and_end() {
        let mut arb = ModesArbiter::new(false);
        let start = arb.begin_phone_call();
        let apps = start
            .get("params")
            .and_then(|p| p.dict_array("appStates"))
            .expect("apps");
        assert_eq!(apps[0].dict_i64("entity"), Some(1));
        let end = arb.end_phone_call();
        let apps = end
            .get("params")
            .and_then(|p| p.dict_array("appStates"))
            .expect("apps");
        assert_eq!(apps[0].dict_i64("entity"), Some(0));
    }

    #[test]
    fn car_takes_screen_and_hands_it_back() {
        let mut arb = ModesArbiter::new(false);
        let take = Value::dict([(
            "resources",
            Value::Array(vec![Value::dict([
                ("resourceID", Value::Int(1)),
                ("transferType", Value::Int(1)),
                ("transferPriority", Value::Int(500)),
            ])]),
        )]);
        let out = arb.on_change_modes(&take);
        assert!(out.screen_taken_by_car && out.changed);
        assert_eq!(out.reply.dict_i64("status"), Some(0));
        let body = arb.take_screen_back().expect("screen back");
        let screen = body
            .get("params")
            .and_then(|p| p.dict_array("resources"))
            .expect("res")[0]
            .clone();
        assert_eq!(screen.dict_i64("entity"), Some(1));
        assert_eq!(screen.dict_i64("permanentEntity"), Some(1));
        assert!(arb.take_screen_back().is_none());
    }

    #[test]
    fn car_borrow_and_unborrow_audio() {
        let mut arb = ModesArbiter::new(false);
        let borrow = |t: i64| {
            Value::dict([(
                "resources",
                Value::Array(vec![Value::dict([
                    ("resourceID", Value::Int(2)),
                    ("transferType", Value::Int(t)),
                ])]),
            )])
        };
        assert!(arb.on_change_modes(&borrow(3)).audio_taken_by_car);
        assert!(!arb.on_change_modes(&borrow(4)).audio_taken_by_car);
    }

    #[test]
    fn unknown_app_state_and_resource_are_ignored() {
        let mut arb = ModesArbiter::new(false);
        let before = arb.state();
        let out = arb.on_change_modes(&Value::dict([
            (
                "resources",
                Value::Array(vec![Value::dict([
                    ("resourceID", Value::Int(9)),
                    ("transferType", Value::Int(1)),
                ])]),
            ),
            (
                "appStates",
                Value::Array(vec![Value::dict([("appStateID", Value::Int(42))])]),
            ),
        ]));
        assert_eq!(arb.state(), before);
        assert!(!out.changed);
    }

    #[test]
    fn give_screen_to_car_then_back() {
        let mut arb = ModesArbiter::new(false);
        let body = arb.give_screen_to_car();
        let screen = body
            .get("params")
            .and_then(|p| p.dict_array("resources"))
            .expect("res")[0]
            .clone();
        assert_eq!(screen.dict_i64("entity"), Some(2));
        assert_eq!(screen.dict_i64("permanentEntity"), Some(2));
        assert!(arb.screen_held_by_car());
    }

    #[test]
    fn car_taking_audio_during_a_voice_turn_is_not_overwritten_at_its_end() {
        let mut arb = ModesArbiter::new(false);
        arb.begin_voice_turn();
        let take = Value::dict([(
            "resources",
            Value::Array(vec![Value::dict([
                ("resourceID", Value::Int(2)),
                ("transferType", Value::Int(1)),
            ])]),
        )]);
        assert!(ModesArbiter::mentions_state(&take));
        let outcome = arb.on_change_modes(&take);
        assert!(outcome.audio_taken_by_car);
        arb.end_voice_turn();
        assert!(arb.audio_held_by_car(), "the car keeps MainAudio");
        assert!(!arb.voice_turn_active());
        assert!(!ModesArbiter::mentions_state(&Value::dict([(
            "reasonStr",
            Value::text("nothing")
        )])));
    }

    #[test]
    fn call_audio_borrows_from_the_car_and_gives_it_back() {
        let mut arb = ModesArbiter::new(false);
        // The car owns MainAudio (its radio plays).
        arb.on_change_modes(&Value::dict([(
            "resources",
            Value::Array(vec![Value::dict([
                ("resourceID", Value::Int(2)),
                ("transferType", Value::Int(1)),
            ])]),
        )]));
        arb.begin_call_audio();
        assert!(!arb.audio_held_by_car());
        assert!(arb.phone_call_active());
        assert_eq!(arb.state().audio.permanent, Entity::Accessory);
        arb.end_call_audio(false);
        assert!(arb.audio_held_by_car());
        assert!(!arb.phone_call_active());
    }

    #[test]
    fn a_turn_or_a_call_only_borrows_the_sound_from_the_radio() {
        let resource = |id, kind| {
            let transfer = Value::dict([
                ("resourceID", Value::Int(id)),
                ("transferType", Value::Int(kind)),
            ]);
            Value::dict([("resources", Value::Array(vec![transfer]))])
        };
        assert_eq!(ModesArbiter::audio_transfer(&resource(2, 3)), Some(3));
        assert_eq!(ModesArbiter::audio_transfer(&resource(1, 3)), None);
        let mut arb = ModesArbiter::new(false);
        arb.begin_voice_turn();
        assert!(!arb.sound_is_cars());
        arb.end_voice_turn();
        arb.on_change_modes(&resource(2, 1));
        arb.begin_voice_turn();
        // The camera takes the screen meanwhile.
        arb.on_change_modes(&resource(1, 1));
        assert!(!arb.audio_held_by_car() && arb.sound_is_cars());
        arb.end_voice_turn();
        assert!(arb.sound_is_cars());
        arb.begin_call_audio();
        assert!(arb.sound_is_cars());
        // The radio is switched off during the call.
        arb.on_change_modes(&resource(2, 2));
        assert!(!arb.sound_is_cars());
        arb.end_call_audio(false);
        assert!(!arb.sound_is_cars());
    }
}
