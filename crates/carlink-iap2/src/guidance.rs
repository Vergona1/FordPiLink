//! The next turns for the car's own displays (spec 02 §6.9).
//!
//! The car declares its displays in the identification and asks for turns with
//! 0x5200. Each display gets every new turn (0x5202) and then what changed
//! (0x5201) with the list of turns, at most once a second. The order, the pace
//! and the format of the distances are not proven on a car.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::Bytes;
use carlink_core::nav::{Guidance, GuidanceState, Turn, TurnKind};
use tracing::debug;

use crate::csm::{Message, Param, id};

/// Least time between two updates of one display.
const INTERVAL: Duration = Duration::from_secs(1);
/// A route that is not told again for this long is taken off the displays.
const LIFE: Duration = Guidance::FRESH.saturating_add(Guidance::COUNT_DOWN);
/// Most turns in a list, also when a display declares more or nothing.
const MAX_TURNS: usize = 10;

/// RouteGuidanceDisplayComponent in the identification.
const DISPLAY_COMPONENT: u16 = 30;

/// Parameters of 0x5201.
mod update {
    pub const DISPLAY: u16 = 0;
    pub const STATE: u16 = 1;
    pub const ROAD: u16 = 3;
    pub const DESTINATION: u16 = 4;
    pub const ARRIVAL: u16 = 5;
    pub const SECONDS_LEFT: u16 = 6;
    pub const METRES_LEFT: u16 = 7;
    pub const METRES_TO_TURN: u16 = 10;
    pub const TURN_LIST: u16 = 13;
    pub const TURN_COUNT: u16 = 14;
    pub const SUPPORTS_GUIDANCE: u16 = 20;
}

/// The parameters of an update without its display: id and data.
type Fields = BTreeMap<u16, Bytes>;

/// One display of the car and what it knows.
#[derive(Debug)]
struct Display {
    id: u16,
    /// Longest texts in bytes; 0 for a text the display does not declare.
    road_max: usize,
    destination_max: usize,
    turn_road_max: usize,
    turns_max: usize,
    asked: bool,
    /// The car wants to know whether the source supports guidance.
    supports_flag: bool,
    /// The display shows a route, or has to be told that there is none.
    on: bool,
    /// The route may have changed since the last update.
    pending: bool,
    last: Option<Instant>,
    told: Fields,
    /// The turns in the list, each with its index.
    listed: Vec<(u16, Turn)>,
    next_index: u16,
}

impl Display {
    fn parse(component: &Param) -> Option<Self> {
        let members = component.group();
        let value = |id| members.iter().find(|p| p.id == id).and_then(Param::as_u16);
        let limit = |id| value(id).map_or(0, usize::from);
        Some(Self {
            id: value(0)?,
            road_max: limit(2),
            destination_max: limit(3),
            turn_road_max: limit(4),
            turns_max: value(6).map_or(MAX_TURNS, |n| MAX_TURNS.min(n.into())),
            asked: false,
            supports_flag: false,
            on: false,
            pending: false,
            last: None,
            told: Fields::new(),
            listed: Vec::new(),
            next_index: 0,
        })
    }

    /// Forgets what the display knows, so everything is told again.
    fn forget(&mut self) {
        self.told.clear();
        self.listed.clear();
        self.next_index = 0;
        self.pending = true;
    }

    fn no_route(&mut self) -> Message {
        self.forget();
        self.on = false;
        Message::new(id::ROUTE_GUIDANCE_UPDATE)
            .u16(update::DISPLAY, self.id)
            .u8(update::STATE, 0)
    }

    /// Appends what this display does not know yet of `route`.
    fn update(&mut self, route: &Guidance, out: &mut Vec<Message>) {
        let mut fields = self.fields(route);
        // Only a text and the list can be told as empty. When a number is no
        // longer known the route starts over, so the old one does not stay.
        for text in [update::ROAD, update::DESTINATION] {
            if self.told.contains_key(&text) {
                fields.entry(text).or_insert(Bytes::from_static(&[0]));
            }
        }
        let gone = |id: &u16| {
            !matches!(*id, update::TURN_LIST | update::TURN_COUNT) && !fields.contains_key(id)
        };
        if self.told.keys().any(gone) {
            out.push(self.no_route());
        }

        let turns = &route.turns[..route.turns.len().min(self.turns_max)];
        let new_from = self.list(turns);
        for (index, turn) in &self.listed[new_from..] {
            out.push(self.turn_message(*index, turn));
        }
        if !self.listed.is_empty() || self.told.contains_key(&update::TURN_LIST) {
            let list = self.listed.iter().flat_map(|(i, _)| i.to_be_bytes());
            fields.insert(update::TURN_LIST, list.collect());
            let count = self.listed.len() as u16;
            let count = Bytes::copy_from_slice(&count.to_be_bytes());
            fields.insert(update::TURN_COUNT, count);
        }

        let mut message = Message::new(id::ROUTE_GUIDANCE_UPDATE).u16(update::DISPLAY, self.id);
        for (id, data) in &fields {
            if self.told.get(id) != Some(data) {
                message = message.with(*id, data);
            }
        }
        if message.params.len() > 1 {
            out.push(message);
        }
        self.told = fields;
        self.on = true;
        self.pending = false;
    }

    /// Everything 0x5201 says about `route`, without the list of turns.
    fn fields(&self, route: &Guidance) -> Fields {
        let mut message =
            Message::new(id::ROUTE_GUIDANCE_UPDATE).u8(update::STATE, state_code(route.state));
        if let Some(road) = cut(route.road.as_deref(), self.road_max) {
            message = message.text(update::ROAD, &road);
        }
        if let Some(name) = cut(route.destination.as_deref(), self.destination_max) {
            message = message.text(update::DESTINATION, &name);
        }
        if let Some(arrival) = route.arrival {
            message = message.u64(update::ARRIVAL, arrival);
        }
        if let Some(seconds) = route.seconds_left {
            message = message.u64(update::SECONDS_LEFT, seconds);
        }
        if let Some(metres) = route.metres_left {
            message = distance(message, update::METRES_LEFT, metres);
        }
        if let Some(metres) = route.metres_to_turn {
            message = distance(message, update::METRES_TO_TURN, metres);
        }
        if self.supports_flag {
            message = message.bool(update::SUPPORTS_GUIDANCE, true);
        }
        message.params.into_iter().map(|p| (p.id, p.data)).collect()
    }

    /// Makes `turns` the list of this display. A turn it has keeps its index,
    /// also when the ones before it were passed. Returns where the new ones
    /// begin.
    fn list(&mut self, turns: &[Turn]) -> usize {
        let same = |passed: usize| {
            self.listed[passed..]
                .iter()
                .zip(turns)
                .take_while(|((_, old), new)| old == *new)
                .count()
        };
        // The most turns kept, and of those the fewest passed.
        let (kept, passed) = (0..self.listed.len())
            .map(|passed| (same(passed), passed))
            .max_by_key(|(kept, passed)| (*kept, std::cmp::Reverse(*passed)))
            .unwrap_or_default();
        self.listed.drain(..passed);
        self.listed.truncate(kept);
        for turn in &turns[kept..] {
            self.listed.push((self.next_index, turn.clone()));
            self.next_index = self.next_index.wrapping_add(1);
        }
        kept
    }

    fn turn_message(&self, index: u16, turn: &Turn) -> Message {
        let mut message = Message::new(id::ROUTE_GUIDANCE_MANEUVER)
            .u16(0, self.id)
            .u16(1, index)
            .u8(3, kind_code(turn.kind));
        if let Some(road) = cut(turn.road.as_deref(), self.turn_road_max) {
            message = message.text(4, &road);
        }
        match turn.metres {
            Some(metres) => distance(message, 5, metres),
            None => message,
        }
    }
}

/// The displays of the car and the newest route.
#[derive(Debug)]
pub(crate) struct RouteGuidance {
    /// Answer a request with "no route" when there is none.
    answer_without_route: bool,
    displays: Vec<Display>,
    latest: Option<(Guidance, Instant)>,
    /// Nothing is sent before this: the last messages did not go out.
    hold: Option<Instant>,
}

impl RouteGuidance {
    pub(crate) fn new(answer_without_route: bool) -> Self {
        Self {
            answer_without_route,
            displays: Vec::new(),
            latest: None,
            hold: None,
        }
    }

    /// Takes the displays from the car's identification.
    pub(crate) fn set_displays(&mut self, identification: &Message) {
        self.displays = identification
            .params_with(DISPLAY_COMPONENT)
            .filter_map(Display::parse)
            .collect();
    }

    /// The car forgot everything; the route stays.
    pub(crate) fn link_restarted(&mut self) {
        self.displays.clear();
        self.hold = None;
    }

    /// At least one display asked for turns.
    pub(crate) fn wanted(&self) -> bool {
        self.displays.iter().any(|d| d.asked)
    }

    /// The displays `request` names; all of them when it names none.
    fn named(&mut self, request: &Message) -> impl Iterator<Item = &mut Display> {
        let ids: Vec<u16> = request.params_with(0).filter_map(Param::as_u16).collect();
        let all = !request.has(0);
        self.displays
            .iter_mut()
            .filter(move |d| all || ids.contains(&d.id))
    }

    /// 0x5200. A display that asks again is told everything again.
    pub(crate) fn start(&mut self, request: &Message) {
        let answer = self.answer_without_route;
        let supports_flag = request.has(2);
        let mut found = 0;
        for display in self.named(request) {
            found += 1;
            display.forget();
            display.asked = true;
            display.on = answer;
            display.supports_flag = supports_flag;
            display.last = None;
        }
        debug!(found, "iap2: displays that ask for turns");
    }

    /// 0x5203.
    pub(crate) fn stop(&mut self, request: &Message) {
        for display in self.named(request) {
            display.asked = false;
        }
    }

    /// The newest route, or none.
    pub(crate) fn set(&mut self, route: Option<Guidance>, now: Instant) {
        self.latest = route.map(|route| (route, now));
        for display in &mut self.displays {
            display.pending = true;
        }
    }

    /// The car does not take these messages.
    pub(crate) fn give_up(&mut self) {
        for display in &mut self.displays {
            display.asked = false;
        }
    }

    /// The last messages did not go out: everything is told again, later.
    pub(crate) fn retry(&mut self, now: Instant) {
        self.hold = Some(now + INTERVAL);
        for display in &mut self.displays {
            display.forget();
            display.on = true;
            display.last = None;
        }
    }

    /// The messages to send at `now`, in order.
    pub(crate) fn due(&mut self, now: Instant) -> Vec<Message> {
        if self
            .latest
            .as_ref()
            .is_some_and(|(_, at)| now >= *at + LIFE)
        {
            debug!("iap2: the route is too old to show");
            self.latest = None;
        }
        let mut out = Vec::new();
        if self.hold.is_some_and(|until| now < until) {
            return out;
        }
        self.hold = None;
        for display in self.displays.iter_mut().filter(|d| d.asked) {
            let before = out.len();
            match &self.latest {
                // At once: an old arrow is worse than none.
                None if display.on => out.push(display.no_route()),
                None => {}
                Some((route, _)) => {
                    let early = display.last.is_some_and(|last| now < last + INTERVAL);
                    if display.pending && !early {
                        display.update(route, &mut out);
                    }
                }
            }
            if out.len() > before {
                display.last = Some(now);
            }
        }
        out
    }

    /// When [`due`](Self::due) has to run next.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        if !self.wanted() {
            return None;
        }
        if self.hold.is_some() {
            return self.hold;
        }
        let (_, at) = self.latest.as_ref()?;
        self.displays
            .iter()
            .filter(|d| d.asked && d.pending)
            .filter_map(|d| d.last)
            .map(|last| last + INTERVAL)
            .chain([*at + LIFE])
            .min()
    }
}

/// RouteGuidanceState.
const fn state_code(state: GuidanceState) -> u8 {
    match state {
        GuidanceState::Active => 1,
        GuidanceState::Arrived => 2,
        GuidanceState::Loading => 3,
        GuidanceState::Locating => 4,
        GuidanceState::Rerouting => 5,
    }
}

/// ManeuverType.
const fn kind_code(kind: TurnKind) -> u8 {
    match kind {
        TurnKind::Unknown => 0,
        TurnKind::Left => 1,
        TurnKind::Right => 2,
        TurnKind::UTurn => 4,
        TurnKind::Straight => 5,
        TurnKind::Arrive => 12,
        TurnKind::ExitLeft => 22,
        TurnKind::ExitRight => 23,
        TurnKind::Roundabout { exit } => match exit {
            1..=19 => 27 + exit,
            // The roundabout without an exit.
            _ => 6,
        },
        TurnKind::SharpLeft => 47,
        TurnKind::SharpRight => 48,
        TurnKind::SlightLeft => 49,
        TurnKind::SlightRight => 50,
    }
}

/// Appends metres, the text for the driver and its unit as `id`, `id + 1` and
/// `id + 2`.
fn distance(message: Message, id: u16, metres: u32) -> Message {
    let (text, unit) = shown(metres);
    message.u32(id, metres).text(id + 1, &text).u8(id + 2, unit)
}

/// A distance as a road sign has it, with its DistanceDisplayUnits.
fn shown(metres: u32) -> (String, u8) {
    const MILES: u8 = 1;
    const FEET: u8 = 4;
    let miles = f64::from(metres) / 1_609.344;
    let tenths = (miles * 10.0).round();
    if miles < 0.1 {
        // Never more feet than the tenth of a mile that came before.
        let feet = ((miles * 5_280.0 / 50.0).round() * 50.0).min(500.0);
        (format!("{feet:.0}"), FEET)
    } else if tenths < 100.0 {
        (format!("{:.1}", tenths / 10.0), MILES)
    } else {
        (format!("{miles:.0}"), MILES)
    }
}

/// `text` in at most `max` bytes with the closing zero, cut at the end of a
/// letter. `None` when nothing is left. That the car counts bytes, and the
/// zero, is the careful reading; it is not proven.
fn cut(text: Option<&str>, max: usize) -> Option<String> {
    let room = max.checked_sub(1)?;
    let clean: String = text?.chars().filter(|c| !c.is_control()).collect();
    let clean = clean.trim();
    let mut end = clean.len();
    if end > room {
        // An accent that is a character of its own goes with its letter.
        end = clean
            .char_indices()
            .filter(|(_, c)| !matches!(c, '\u{300}'..='\u{36F}'))
            .map(|(at, _)| at)
            .take_while(|at| *at <= room)
            .last()
            .unwrap_or(0);
    }
    let text = clean[..end].trim_end();
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests;
