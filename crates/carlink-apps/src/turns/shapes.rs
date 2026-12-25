//! What the notifications and Waze's turn panel are made of, for correcting
//! [`super::read`] and [`super::panel`]: names of fields, shapes of values, hashes
//! and shapes of icons, and the pace. No text itself.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::time::Duration;

use carlink_core::nav::{Guidance, GuidanceState, NavApp, TurnKind};
use tokio::time::Instant;

use super::Notice;
use super::grid::Grid;
use super::panel::Piece;
use super::read::{IconTable, Nothing};

/// Most entries of each list.
const MAX_ENTRIES: usize = 200;

/// Most changes of an icon.
const MAX_CHANGES: usize = 1_000;

/// Most different arrows, panels and screens; each takes some lines.
const MAX_DRAWN: usize = 60;

/// Shapes this near are one arrow in the list.
const ONE_ARROW: f32 = 0.06;

/// Limits of the counted pauses, ms; a turn is fresh for 3 s and shown for 8.
const PAUSES: [u128; 4] = [500, 1_500, 3_000, 8_000];

/// One notification from its first report to its end.
#[derive(Debug)]
struct Life {
    app: NavApp,
    first: Instant,
    last: Instant,
    reports: u32,
    /// Pauses up to each of [`PAUSES`], and longer ones.
    pauses: [u32; PAUSES.len() + 1],
    longest: Duration,
    ended: bool,
}

/// Something that was seen, and how often.
#[derive(Debug)]
struct Seen {
    first: Duration,
    times: u32,
}

/// The shape of an icon.
#[derive(Debug)]
struct Arrow {
    grid: Grid,
    seen: Seen,
    places: BTreeSet<String>,
    /// The directions the parser told beside it.
    words: BTreeSet<String>,
    /// What the table of icons says of it.
    known: Option<TurnKind>,
}

/// Collects what the diagnostic shows.
#[derive(Debug)]
pub struct Shapes {
    began: Instant,
    lives: Vec<Life>,
    /// The newest life of each notification.
    by_key: HashMap<(NavApp, String), usize>,
    /// By description, in the order of the first sight.
    kinds: Vec<(String, Seen)>,
    /// Icons, with the directions the words told beside them.
    icons: BTreeMap<(String, String), (Seen, BTreeSet<String>)>,
    arrows: Vec<Arrow>,
    /// Descriptions of Waze's panel, and of its screen when the panel was searched.
    panels: Vec<(String, Seen)>,
    screens: Vec<(String, Seen)>,
    /// The icon in each place now.
    shown: HashMap<(NavApp, String, String), String>,
    changes: Vec<String>,
    changed: bool,
}

impl Shapes {
    pub fn new() -> Self {
        Self {
            began: Instant::now(),
            lives: Vec::new(),
            by_key: HashMap::new(),
            kinds: Vec::new(),
            icons: BTreeMap::new(),
            arrows: Vec::new(),
            panels: Vec::new(),
            screens: Vec::new(),
            shown: HashMap::new(),
            changes: Vec::new(),
            changed: false,
        }
    }

    /// Notes one report and what the parser made of it.
    pub fn note(
        &mut self,
        key: &str,
        notice: &Notice,
        read: &Result<Guidance, Nothing>,
        icons: &IconTable,
    ) {
        let now = Instant::now();
        let since = now.duration_since(self.began);
        self.changed = true;
        self.count(key, notice.app, now);

        let text = describe(notice, read);
        add(&mut self.kinds, MAX_ENTRIES, text, since);

        let told = read.as_ref().ok().and_then(|g| g.turns.first());
        for (place, grid) in &notice.shapes {
            let words = told.map(|turn| direction(turn.kind));
            self.draw(name(place), grid, words, icons, since);
        }
        for (place, hash) in &notice.icons {
            let (place, hash) = (name(place), name(hash));
            let known = self.icons.len();
            let id = (hash.clone(), place.clone());
            if known < MAX_ENTRIES || self.icons.contains_key(&id) {
                let first = Seen {
                    first: since,
                    times: 0,
                };
                let entry = self.icons.entry(id);
                let (seen, words) = entry.or_insert((first, BTreeSet::new()));
                seen.times += 1;
                if let Some(turn) = told {
                    words.insert(direction(turn.kind));
                }
            }
            let slot = (notice.app, key.to_owned(), place.clone());
            let before = self.shown.insert(slot, hash.clone());
            if before.as_ref() != Some(&hash) && self.changes.len() < MAX_CHANGES {
                let at = since.as_secs();
                self.changes.push(format!("+{at} s  {place} {hash}"));
            }
        }
    }

    fn draw(
        &mut self,
        place: String,
        grid: &Grid,
        words: Option<String>,
        icons: &IconTable,
        since: Duration,
    ) {
        let same = |arrow: &Arrow| arrow.grid.apart(grid) <= ONE_ARROW;
        let at = self.arrows.iter().position(same);
        let at = at.unwrap_or(self.arrows.len());
        if at == MAX_DRAWN {
            return;
        }
        if at == self.arrows.len() {
            self.arrows.push(Arrow {
                grid: grid.clone(),
                seen: Seen {
                    first: since,
                    times: 0,
                },
                places: BTreeSet::new(),
                words: BTreeSet::new(),
                known: icons.kind_of(grid),
            });
        }
        let arrow = &mut self.arrows[at];
        arrow.seen.times += 1;
        arrow.places.insert(place);
        arrow.words.extend(words);
    }

    /// Notes one report about Waze's turn panel. `how` it was found is a word of
    /// this program.
    pub fn note_panel(
        &mut self,
        how: &str,
        pieces: &[Piece],
        read: Option<&Result<Guidance, Nothing>>,
    ) {
        let mut text = format!("   {how}\n");
        if let Some(read) = read {
            let _ = writeln!(text, "   read: {}", result(read));
            if pieces
                .iter()
                .all(|p| p.text.is_empty() && p.desc.is_empty())
            {
                text.push_str("   the panel exposes no text\n");
            }
        }
        elements(&mut text, pieces);
        let since = self.began.elapsed();
        self.changed = true;
        add(&mut self.panels, MAX_DRAWN, text, since);
    }

    /// Notes what the whole screen of Waze is made of.
    pub fn note_screen(&mut self, pieces: &[Piece], visited: u32, with_text: u32) {
        let mut text = format!("   {visited} elements looked at, {with_text} with text\n");
        if with_text == 0 {
            text.push_str("   Waze exposes no text here: its panel cannot be read this way\n");
        }
        elements(&mut text, pieces);
        let since = self.began.elapsed();
        self.changed = true;
        add(&mut self.screens, MAX_DRAWN, text, since);
    }

    fn count(&mut self, key: &str, app: NavApp, now: Instant) {
        let slot = (app, key.to_owned());
        if let Some(life) = self.by_key.get(&slot).and_then(|i| self.lives.get_mut(*i)) {
            let pause = now.duration_since(life.last);
            let limit = PAUSES.iter().position(|p| pause.as_millis() <= *p);
            life.pauses[limit.unwrap_or(PAUSES.len())] += 1;
            life.longest = life.longest.max(pause);
            life.last = now;
            life.reports += 1;
        } else if self.lives.len() < MAX_ENTRIES {
            self.by_key.insert(slot, self.lives.len());
            self.lives.push(Life {
                app,
                first: now,
                last: now,
                reports: 1,
                pauses: [0; PAUSES.len() + 1],
                longest: Duration::ZERO,
                ended: false,
            });
        }
    }

    /// The notification is gone.
    pub fn end(&mut self, app: NavApp, key: &str) {
        self.shown.retain(|(a, k, _), _| *a != app || k != key);
        let at = self.by_key.remove(&(app, key.to_owned()));
        if let Some(life) = at.and_then(|i| self.lives.get_mut(i)) {
            life.ended = true;
            self.changed = true;
        }
    }

    /// The text of the file when something is new since the last call.
    pub fn take(&mut self) -> Option<String> {
        std::mem::take(&mut self.changed).then(|| self.text())
    }

    fn text(&self) -> String {
        let mut out = String::from(
            "Notifications of Waze and Google Maps, and the turn panel of Waze. In values\n\
             every letter is x and every digit 9: there are no names and no places in this\n\
             file.\n\nUPDATES\n",
        );
        // Writing into a string cannot fail.
        for (i, life) in self.lives.iter().enumerate() {
            let secs = life.last.duration_since(life.first).as_secs();
            let end = if life.ended { ", then removed" } else { "" };
            let _ = writeln!(
                out,
                "{}. {}: {} reports in {secs} s{end}",
                i + 1,
                life.app.package(),
                life.reports
            );
            let _ = write!(out, "   pauses:");
            for (count, limit) in life.pauses.iter().zip(PAUSES) {
                let _ = write!(out, " up to {} s: {count};", limit as f64 / 1_000.0);
            }
            let more = life.pauses[PAUSES.len()];
            let longest = life.longest.as_secs_f64();
            let _ = writeln!(out, " more: {more}; longest {longest:.1} s");
        }
        let mut list = |title: &str, entries: &[(String, Seen)]| {
            let _ = writeln!(out, "\n{title}");
            for (i, (text, seen)) in entries.iter().enumerate() {
                let at = seen.first.as_secs();
                let _ = writeln!(out, "{}. {} times, first at +{at} s", i + 1, seen.times);
                out.push_str(text);
            }
        };
        list("CONTENTS", &self.kinds);
        list("WAZE PANEL", &self.panels);
        list("WAZE SCREEN, where the panel was searched", &self.screens);
        out.push_str(
            "\nSHAPES OF ICONS\nTo name an arrow, put its last line into \"shapes\": [] of\n\
             turn-icons.json with the direction instead of the question mark. The guess is\n\
             never used.\n",
        );
        for (i, arrow) in self.arrows.iter().enumerate() {
            let list = |words: &BTreeSet<String>| {
                let words: Vec<&str> = words.iter().map(String::as_str).collect();
                words.join(", ")
            };
            let or_not = |kind: Option<TurnKind>| kind.map_or_else(|| "nothing".into(), direction);
            let _ = writeln!(
                out,
                "{}. {}: {} times, first at +{} s; read: {}; table: {}; guess: {}",
                i + 1,
                list(&arrow.places),
                arrow.seen.times,
                arrow.seen.first.as_secs(),
                list(&arrow.words),
                or_not(arrow.known),
                or_not(arrow.grid.guess()),
            );
            for row in arrow.grid.rows() {
                let _ = writeln!(out, "   |{row}|");
            }
            let cells = arrow.grid.digits();
            let _ = writeln!(out, "   {{\"kind\": \"?\", \"cells\": \"{cells}\"}}");
        }
        out.push_str("\nICONS, with the directions read beside them\n");
        for ((hash, place), (seen, words)) in &self.icons {
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            let (at, times) = (seen.first.as_secs(), seen.times);
            let words = words.join(", ");
            let _ = writeln!(
                out,
                "{hash} {place}: {times} times, first at +{at} s: {words}"
            );
        }
        out.push_str("\nCHANGES OF ICONS\n");
        for change in &self.changes {
            let _ = writeln!(out, "{change}");
        }
        out
    }
}

/// Counts a description, or adds it while there is room.
fn add(to: &mut Vec<(String, Seen)>, most: usize, text: String, since: Duration) {
    if let Some((_, seen)) = to.iter_mut().find(|(t, _)| *t == text) {
        seen.times += 1;
    } else if to.len() < most {
        let first = Seen {
            first: since,
            times: 1,
        };
        to.push((text, first));
    }
}

/// Elements of Waze: their names, and what their texts look like.
fn elements(out: &mut String, pieces: &[Piece]) {
    for piece in pieces {
        let res = if piece.res.is_empty() {
            "-".to_owned()
        } else {
            name(&piece.res)
        };
        let _ = write!(out, "   {res} {}", name(&piece.class));
        for (what, text) in [("text", &piece.text), ("description", &piece.desc)] {
            if !text.is_empty() {
                let _ = write!(out, " {what}=\"{}\"", shape(text));
            }
        }
        out.push('\n');
    }
}

fn describe(notice: &Notice, read: &Result<Guidance, Nothing>) -> String {
    let shaped = |t: &Option<String>| t.as_deref().map_or_else(|| "-".to_owned(), shape);
    // Android's own words for the category tell nothing about a route.
    let category = match notice.category.as_deref() {
        Some(
            c @ ("navigation" | "service" | "status" | "alarm" | "call" | "email" | "err" | "event"
            | "msg" | "progress" | "promo" | "recommendation" | "reminder" | "social" | "sys"
            | "transport"),
        ) => c.to_owned(),
        _ => shaped(&notice.category),
    };
    let mut out = format!(
        "   {} ongoing={} category={category} channel={}\n   read: {}\n",
        notice.app.package(),
        notice.ongoing,
        shaped(&notice.channel),
        result(read),
    );
    for (field, value) in &notice.texts {
        let _ = writeln!(out, "   {} = \"{}\"", name(field), shape(value));
    }
    for (field, kind) in &notice.kinds {
        let _ = writeln!(out, "   {} is a {}", name(field), name(kind));
    }
    for (place, _) in &notice.icons {
        let _ = writeln!(out, "   {} is an icon with a hash", name(place));
    }
    out
}

/// What the parser found: which parts, not what is in them.
fn result(read: &Result<Guidance, Nothing>) -> String {
    let guidance = match read {
        Ok(guidance) => guidance,
        Err(nothing) => return format!("nothing, {}", nothing.text()),
    };
    let mut parts = Vec::new();
    match guidance.turns.first() {
        Some(turn) => {
            parts.push(direction(turn.kind));
            if turn.road.is_some() {
                parts.push("road".into());
            }
        }
        None => parts.push(
            match guidance.state {
                GuidanceState::Active => "active",
                GuidanceState::Arrived => "arrived",
                GuidanceState::Loading => "loading",
                GuidanceState::Locating => "locating",
                GuidanceState::Rerouting => "rerouting",
            }
            .into(),
        ),
    }
    for (there, name) in [
        (guidance.metres_to_turn.is_some(), "distance"),
        (guidance.metres_left.is_some(), "distance left"),
        (guidance.seconds_left.is_some(), "time left"),
        (guidance.arrival.is_some(), "arrival"),
        (guidance.turns.len() > 1, "next road"),
    ] {
        if there {
            parts.push(name.into());
        }
    }
    parts.join(", ")
}

/// A direction as it is written in the table of icons.
fn direction(kind: TurnKind) -> String {
    serde_json::to_string(&kind).unwrap_or_default()
}

/// Letters become x and digits 9; of the rest only common signs stay.
fn shape(value: &str) -> String {
    let one = |c: char| match c {
        c if c.is_alphabetic() => 'x',
        c if c.is_numeric() => '9',
        c if c.is_ascii_punctuation() => c,
        c if c.is_whitespace() => ' ',
        '\u{b7}' | '\u{2022}' | '\u{2013}' | '\u{2014}' | '\u{2019}' | '\u{2026}' => c,
        _ => '?',
    };
    value.chars().map(one).collect()
}

/// The name of a field or type: a word of a program. Anything else in it is
/// made unreadable.
fn name(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-$".contains(c);
    if text.chars().all(plain) {
        text.to_owned()
    } else {
        shape(text)
    }
}

#[cfg(test)]
mod tests {
    use super::super::grid::drawn;
    use super::super::panel::read_panel;
    use super::super::read::read;
    use super::*;
    use crate::waze::TurnLabels;

    fn notice() -> Notice {
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        Notice {
            app: NavApp::Waze,
            ongoing: true,
            category: Some("navigation".into()),
            channel: Some("Secretchannel_7".into()),
            texts: vec![
                pair("title", "0.4 mi"),
                pair(
                    "text",
                    "Turn right onto Secret\u{e9}st St \u{b7} \u{1f600}\u{202e}",
                ),
                pair("Odd Secretname", "1"),
            ],
            kinds: vec![pair("user", "Person")],
            icons: vec![pair("large", "0123456789abcdef")],
            shapes: vec![("large".into(), drawn::arrow(90.0, 0.12, 96))],
        }
    }

    #[test]
    fn values_lose_every_letter_and_digit() {
        assert_eq!(shape("0.4 mi, 12:05"), "9.9 xx, 99:99");
        assert_eq!(shape("\u{c9}\u{4e2d}\u{bd}\u{663}\n\u{1f600}"), "xx99 ?");
        assert_eq!(name("view.nav_dist2"), "view.nav_dist2");
        assert_eq!(name("Main St"), "xxxx xx");
    }

    #[tokio::test(start_paused = true)]
    async fn the_file_tells_the_make_up_and_the_pace_but_no_text() {
        let mut shapes = Shapes::new();
        assert_eq!(shapes.take(), None);
        let mut notice = notice();
        let table = IconTable::default();
        for pause in [1_000, 1_000, 2_000, 20_000] {
            shapes.note("k1", &notice, &read(&notice, &table), &table);
            tokio::time::advance(Duration::from_millis(pause)).await;
        }
        notice.icons[0].1 = "00000000000000aa".into();
        shapes.note("k1", &notice, &read(&notice, &table), &table);
        shapes.end(NavApp::Waze, "k1");
        shapes.end(NavApp::Waze, "unknown");
        shapes.note("k1", &notice, &read(&notice, &table), &table);
        let text = shapes.take().unwrap();
        assert_eq!(shapes.take(), None);
        for part in [
            "1. com.waze: 5 reports in 24 s, then removed",
            "up to 1.5 s: 2; up to 3 s: 1; up to 8 s: 0; more: 1; longest 20.0 s",
            "2. com.waze: 1 reports",
            "1. 6 times, first at +0 s",
            "category=navigation channel=xxxxxxxxxxxxx_9",
            "read: \"right\", road, distance",
            "title = \"9.9 xx\"",
            "user is a Person",
            "0123456789abcdef large: 4 times, first at +0 s: \"right\"",
            "+24 s  large 00000000000000aa",
        ] {
            assert!(text.contains(part), "{part}\n{text}");
        }
        let low = text.to_lowercase();
        for private in ["secret", "0.4", "onto", "\u{1f600}", "k1"] {
            assert!(!low.contains(private), "{private}\n{text}");
        }
    }

    #[test]
    fn arrows_are_drawn_and_can_be_named() {
        let mut shapes = Shapes::new();
        let mut notice = notice();
        let table = IconTable::default();
        for angle in [90.0, 90.0, -45.0] {
            notice.shapes[0].1 = drawn::arrow(angle, 0.12, 96);
            shapes.note("k", &notice, &Err(Nothing::NoTurn), &table);
        }
        let text = shapes.text();
        assert!(text.contains("1. large: 2 times") && text.contains("guess: \"right\""));
        assert!(text.contains("2. large: 1 times"), "{text}");
        assert!(text.contains("guess: \"slight_left\"") && text.contains("####"));
        // The line can be used as it is.
        let line = text.lines().find(|l| l.contains("cells")).unwrap();
        let entry = line.replace('?', "right");
        let table = format!("{{\"shapes\": [{entry}]}}");
        let table = IconTable::from_entries(serde_json::from_str(&table).unwrap());
        let right = drawn::arrow(90.0, 0.12, 81);
        assert_eq!(table.kind_of(&right), Some(TurnKind::Right));
        assert_eq!(table.kind_of(&notice.shapes[0].1), None);
    }

    #[test]
    fn the_panel_is_told_without_its_text() {
        let piece = |res: &str, text: &str, desc: &str| Piece {
            res: res.into(),
            class: "TextView".into(),
            text: text.into(),
            desc: desc.into(),
        };
        let mut shapes = Shapes::new();
        let pieces = [
            piece("navBarDistance", "0.2 miles", ""),
            piece("", "Secret St", "Secret Lane"),
        ];
        let read = read_panel(&pieces, &TurnLabels::default());
        shapes.note_panel("found by names", &pieces, Some(&read));
        let empty = [piece("panel", "", "")];
        shapes.note_panel("found by names", &empty, Some(&Err(Nothing::NoTurn)));
        shapes.note_screen(&empty, 90, 0);
        let text = shapes.take().unwrap();
        for part in [
            "read: \"unknown\", road, distance",
            "navBarDistance TextView text=\"9.9 xxxxx\"",
            "- TextView text=\"xxxxxx xx\" description=\"xxxxxx xxxx\"",
            "the panel exposes no text",
            "90 elements looked at, 0 with text",
            "Waze exposes no text here",
        ] {
            assert!(text.contains(part), "{part}\n{text}");
        }
        assert!(!text.to_lowercase().contains("secret") && !text.contains("0.2"));
    }

    #[test]
    fn the_file_is_bounded() {
        let mut shapes = Shapes::new();
        let mut notice = notice();
        for i in 0..2 * MAX_CHANGES {
            notice.icons[0].1 = format!("{i:016x}");
            notice.texts[0].1 = "x ".repeat(i % 600) + "y";
            let read = Err(Nothing::NoTurn);
            shapes.note(&i.to_string(), &notice, &read, &IconTable::default());
            let piece = Piece {
                res: format!("r{i}"),
                class: "View".into(),
                text: String::new(),
                desc: String::new(),
            };
            shapes.note_screen(std::slice::from_ref(&piece), 1, 0);
            shapes.note_panel("found", &[piece], None);
        }
        assert_eq!(shapes.lives.len(), MAX_ENTRIES);
        assert_eq!(shapes.kinds.len(), MAX_ENTRIES);
        assert_eq!(shapes.icons.len(), MAX_ENTRIES);
        assert_eq!(shapes.changes.len(), MAX_CHANGES);
        assert_eq!(shapes.arrows.len(), 1);
        assert_eq!(shapes.panels.len(), MAX_DRAWN);
        assert_eq!(shapes.screens.len(), MAX_DRAWN);
    }
}
