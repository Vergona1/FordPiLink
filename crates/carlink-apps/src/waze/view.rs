//! One look at Waze: finds elements, tells screens apart and reads numbers.

use std::collections::HashMap;
use std::sync::Arc;

use carlink_core::error::ServiceError;
use carlink_core::nav::{RouteOption, RouteProgress};

use super::labels::{El, Labels, fold};
use crate::app_screen::{Node, Screen};

/// Most routes that are read from a list.
const MAX_ROUTES: usize = 9;

/// Most levels between the label of a switch and the row around both.
const ROW_LEVELS: usize = 4;

/// Which screen it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    /// The map, with or without a route.
    Map,
    /// "What do you see?"
    ReportMenu,
    /// The second report screen, which sends itself after some seconds.
    ReportSheet,
    /// The panel behind the trip bar.
    TripPanel,
    /// "New drive" or "Add a stop"?
    DriveOrStop,
    /// A place, with "Go".
    Destination,
    /// The routes to a destination.
    Routes,
    /// The menu or a page of the settings.
    Settings,
    Unknown,
}

impl Place {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Map => "map",
            Self::ReportMenu => "report_menu",
            Self::ReportSheet => "report_sheet",
            Self::TripPanel => "trip_panel",
            Self::DriveOrStop => "drive_or_stop",
            Self::Destination => "place_page",
            Self::Routes => "routes",
            Self::Settings => "settings",
            Self::Unknown => "unknown",
        }
    }
}

/// An entry of a list that can be pressed.
#[derive(Debug, Clone)]
pub(super) struct Row<T> {
    /// What to press, an index into the nodes.
    pub node: usize,
    pub what: T,
}

/// A switch in the settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Switch {
    pub node: usize,
    pub on: bool,
}

pub(super) struct View {
    screen: Screen,
    labels: Arc<Labels>,
    index: HashMap<u32, usize>,
    /// The folded text and description of each node.
    folded: Vec<(String, String)>,
    /// Not there for the driver: without size, or an alert of other drivers.
    hidden: Vec<bool>,
}

impl View {
    pub fn new(screen: Screen, labels: Arc<Labels>) -> Self {
        let nodes = &screen.nodes;
        let index = nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
        let folded = nodes
            .iter()
            .map(|n| (fold(&n.text), fold(&n.desc)))
            .collect();
        let mut view = Self {
            hidden: vec![false; nodes.len()],
            index,
            folded,
            labels,
            screen,
        };
        view.hidden = view.find_hidden();
        view
    }

    fn find_hidden(&self) -> Vec<bool> {
        let alerts = &self.labels.get(El::Alert).res;
        let is_alert = |n: &Node| alerts.iter().any(|a| n.res.starts_with(a.as_str()));
        let hidden = |i: usize| {
            let node = &self.nodes()[i];
            let [left, top, right, bottom] = node.bounds;
            let no_size = node.bounds != [0; 4] && (right <= left || bottom <= top);
            let mut chain = self.chain(i).map(|i| &self.nodes()[i]);
            no_size || chain.any(is_alert)
        };
        (0..self.nodes().len()).map(hidden).collect()
    }

    pub fn look(&self) -> u64 {
        self.screen.look
    }

    pub fn nodes(&self) -> &[Node] {
        &self.screen.nodes
    }

    pub fn labels(&self) -> &Labels {
        &self.labels
    }

    fn parent(&self, i: usize) -> Option<usize> {
        self.index.get(&self.nodes()[i].parent?).copied()
    }

    /// The node and everything around it, inside out.
    fn chain(&self, i: usize) -> impl Iterator<Item = usize> {
        // The link checks that parents form no circle; a limit costs nothing.
        std::iter::successors(Some(i), |i| self.parent(*i)).take(self.nodes().len())
    }

    fn contains(&self, outer: usize, inner: usize) -> bool {
        self.chain(inner).any(|i| i == outer)
    }

    /// The nodes of an element: by its whole text, else by its resource name,
    /// else by words in it.
    pub fn hits(&self, el: El) -> Vec<usize> {
        let label = self.labels.get(el);
        let shown = || (0..self.nodes().len()).filter(|i| !self.hidden[*i]);
        let is = |list: &[String], text: &str| {
            !text.is_empty()
                && (list.iter().any(|l| l == text)
                    || el.counts_down() && list.iter().any(|l| l == without_count(text)))
        };
        let mut hits: Vec<usize> = shown()
            .filter(|i| {
                let (text, desc) = &self.folded[*i];
                is(&label.text, text) || is(&label.text, desc) || is(&label.desc, desc)
            })
            .collect();
        if el == El::SendReport {
            // The button on the map may be called "Report" too.
            let map = &self.labels.get(El::MapReport).res;
            hits.retain(|i| !self.chain(*i).any(|i| map.contains(&self.nodes()[i].res)));
        }
        if !hits.is_empty() {
            return hits;
        }
        for res in &label.res {
            hits = shown().filter(|i| self.nodes()[*i].res == *res).collect();
            if !hits.is_empty() {
                return hits;
            }
        }
        let has_words = |i: &usize| {
            let (text, desc) = &self.folded[*i];
            let mut words = label.words.iter();
            words.any(|w| has_words(text, w) || has_words(desc, w))
        };
        shown().filter(has_words).collect()
    }

    pub fn has(&self, el: El) -> bool {
        !self.hits(el).is_empty()
    }

    /// What takes the press for a node.
    fn target(&self, i: usize) -> usize {
        self.chain(i)
            .find(|i| self.nodes()[*i].clickable)
            .unwrap_or(i)
    }

    /// The one thing to press for an element. Several equally good ones, or
    /// one that stands for another button as well, are an error.
    pub fn find(&self, el: El) -> Result<Option<usize>, ServiceError> {
        let hits = self.hits(el);
        let mut targets: Vec<usize> = hits.iter().map(|i| self.target(*i)).collect();
        targets.sort_unstable();
        targets.dedup();
        // Of nested ones the inner one is meant.
        let all = targets.clone();
        targets.retain(|outer| !all.iter().any(|t| t != outer && self.contains(*outer, *t)));
        let target = match targets[..] {
            [] => return Ok(None),
            [one] => one,
            _ => return Err(unclear(el)),
        };
        // The trip bar is one big button around smaller things.
        if el != El::TripBar {
            let others = El::ALL.iter().filter(|o| o.is_button() && **o != el);
            for other in others.filter(|o| **o != El::TripBar) {
                let mut found = self.hits(*other).into_iter();
                if found.any(|i| !hits.contains(&i) && self.target(i) == target) {
                    return Err(unclear(el));
                }
            }
        }
        Ok(Some(target))
    }

    pub fn place(&self) -> Place {
        let kinds = El::KINDS.iter().filter(|k| self.has(**k)).count();
        let menu = kinds >= 3 || self.has(El::ReportMenu);
        let details = El::KINDS.iter().filter_map(|k| k.detail());
        let details: usize = details.map(|d| self.hits(d).len()).sum();
        if self.has(El::SendReport)
            && (details >= 2 || (!menu && (details > 0 || kinds > 0) && self.has(El::CancelReport)))
        {
            return Place::ReportSheet;
        }
        if menu {
            return Place::ReportMenu;
        }
        if self.has(El::NewDrive) {
            return Place::DriveOrStop;
        }
        let rows = self.routes().len();
        if self.has(El::GoNow) || self.has(El::RouteList) || rows >= 2 {
            return Place::Routes;
        }
        if self.has(El::StopGuidance) || (self.has(El::AddStop) && self.driving()) {
            return Place::TripPanel;
        }
        if self.has(El::Go) || self.has(El::AddStop) {
            return Place::Destination;
        }
        let avoid = [El::AvoidTolls, El::AvoidHighways, El::AvoidFerries];
        if avoid.iter().any(|el| self.has(*el)) || self.has(El::Settings) {
            return Place::Settings;
        }
        if self.has(El::MapReport) || self.driving() {
            return Place::Map;
        }
        Place::Unknown
    }

    /// The second report screen is open for this kind and for no other.
    pub fn is_sheet_of(&self, kind: El) -> bool {
        if self.place() != Place::ReportSheet {
            return false;
        }
        let only = |found: Vec<El>| found == [kind];
        let by = |test: &dyn Fn(El) -> bool| {
            let kinds = El::KINDS.iter().copied();
            kinds.filter(|k| test(*k)).collect::<Vec<_>>()
        };
        let details = by(&|k| k.detail().is_some_and(|d| self.has(d)));
        if details.is_empty() {
            only(by(&|k| self.has(k)))
        } else {
            only(details)
        }
    }

    /// A tip that can be closed without agreeing to anything.
    pub fn tip(&self) -> Option<usize> {
        if self.has(El::HandsOff) {
            return None;
        }
        self.find(El::DismissTip).ok().flatten()
    }

    /// The list that shows more when it is scrolled, the largest if several.
    pub fn list(&self) -> Option<usize> {
        let lists = (0..self.nodes().len()).filter(|i| self.nodes()[*i].scrollable);
        let lists = lists.filter(|i| !self.hidden[*i]);
        lists.max_by_key(|i| self.inside(*i).len())
    }

    /// The text field to type into.
    pub fn search_field(&self) -> Option<usize> {
        let editable = |i: &usize| self.nodes()[*i].editable && !self.hidden[*i];
        let mut fields: Vec<usize> = self.hits(El::SearchField);
        fields.retain(editable);
        if fields.is_empty() {
            fields = (0..self.nodes().len()).filter(editable).collect();
        }
        match fields[..] {
            [one] => Some(one),
            _ => None,
        }
    }

    fn inside(&self, outer: usize) -> Vec<usize> {
        let nodes = 0..self.nodes().len();
        nodes.filter(|i| self.contains(outer, *i)).collect()
    }

    /// The pieces of text in an element, in reading order. Descriptions count
    /// where there is no text; "18 min · 12 mi" is two pieces.
    fn pieces(&self, outer: usize) -> Vec<String> {
        let mut pieces: Vec<String> = Vec::new();
        for i in self.inside(outer) {
            if self.hidden[i] {
                continue;
            }
            let node = &self.nodes()[i];
            let text = if node.text.is_empty() {
                &node.desc
            } else {
                &node.text
            };
            for piece in split(text) {
                if !pieces.iter().any(|p| p == piece) {
                    pieces.push(piece.to_owned());
                }
            }
        }
        pieces
    }

    /// The first text of an element.
    fn text_of(&self, el: El) -> Option<String> {
        let nodes = self.hits(el).into_iter().map(|i| &self.nodes()[i]);
        let mut texts = nodes.map(|n| if n.text.is_empty() { &n.desc } else { &n.text });
        texts.find(|t| !t.is_empty()).cloned()
    }

    /// The trip bar, or `None` without a route.
    fn trip_bar(&self) -> Option<usize> {
        let trip = [El::ArrivalTime, El::TimeLeft, El::DistanceLeft];
        let hit = trip.iter().flat_map(|el| self.hits(*el)).find(|i| {
            let (text, desc) = &self.folded[*i];
            !text.is_empty() || !desc.is_empty()
        });
        let eta = |i: &usize| {
            let (text, desc) = &self.folded[*i];
            let is_eta = |t: &String| {
                t.strip_prefix("eta ")
                    .is_some_and(|rest| split(rest).any(|p| clock(p).is_some()))
            };
            !self.hidden[*i] && (is_eta(text) || is_eta(desc))
        };
        hit.or_else(|| (0..self.nodes().len()).find(eta))
            .map(|i| self.target(i))
    }

    /// Waze guides to a destination.
    pub fn driving(&self) -> bool {
        self.trip_bar().is_some()
            || self.text_of(El::TurnDistance).is_some()
            || self.text_of(El::TurnStreet).is_some()
    }

    /// What to press for the trip panel.
    pub fn find_trip_bar(&self) -> Result<Option<usize>, ServiceError> {
        match self.trip_bar() {
            Some(bar) => Ok(Some(bar)),
            None => self.find(El::TripBar),
        }
    }

    pub fn progress(&self) -> Option<RouteProgress> {
        if !self.driving() {
            return None;
        }
        let bar = self.trip_bar().map(|i| self.pieces(i)).unwrap_or_default();
        // "18" and "min" may be two elements.
        let mut pieces = bar.clone();
        pieces.extend(bar.windows(2).map(|p| p.join(" ")));
        let of = |el| self.text_of(el);
        let first = |own: Option<String>, read: fn(&str) -> Option<String>| {
            let mut all = own
                .iter()
                .flat_map(|t| split(t))
                .chain(pieces.iter().map(|p| p.as_str()));
            all.find_map(read)
        };
        let left = of(El::TimeLeft);
        let left = left.iter().flat_map(|t| split(t));
        let minutes_left = left
            .chain(pieces.iter().map(|p| p.as_str()))
            .find_map(minutes);
        let street = of(El::TurnStreet);
        let toward = of(El::TurnToward).map(|t| {
            let t = t.trim_matches(['(', ')']).trim();
            let named = fold(t).starts_with("toward");
            if named {
                t.to_owned()
            } else {
                format!("toward {t}")
            }
        });
        // Left or right is mostly only a picture. What is not there in words
        // is left out.
        let turn = [of(El::TurnDirection), street, toward];
        let turn: Vec<String> = turn.into_iter().flatten().collect();
        Some(RouteProgress {
            arrival: first(of(El::ArrivalTime), clock),
            minutes_left,
            distance_left: first(of(El::DistanceLeft), distance),
            next_turn: (!turn.is_empty()).then(|| turn.join(", ")),
            next_turn_distance: of(El::TurnDistance),
        })
    }

    /// The offered routes: every element to press that has a driving time.
    pub fn routes(&self) -> Vec<Row<RouteOption>> {
        let bar = self.trip_bar();
        let mut rows: Vec<Row<RouteOption>> = Vec::new();
        for (i, node) in self.nodes().iter().enumerate() {
            let has_time = |t: &str| split(t).any(|p| minutes(p).is_some());
            if self.hidden[i] || !(has_time(&node.text) || has_time(&node.desc)) {
                continue;
            }
            let row = self.target(i);
            let is_row = self.nodes()[row].clickable
                && Some(row) != bar
                && !rows.iter().any(|r| r.node == row)
                // Not the list itself and not a button with a time on it.
                && !self.inside(row).iter().any(|i| self.nodes()[*i].scrollable)
                && ![El::GoNow, El::Go, El::StopGuidance, El::AddStop]
                    .iter()
                    .any(|el| self.hits(*el).iter().any(|i| self.contains(row, *i)));
            if is_row && rows.len() < MAX_ROUTES {
                let what = self.route(row);
                rows.push(Row { node: row, what });
            }
        }
        for (number, row) in (1..).zip(&mut rows) {
            row.what.number = number;
        }
        rows
    }

    fn route(&self, row: usize) -> RouteOption {
        let pieces = self.pieces(row);
        let within = |el: El| self.hits(el).into_iter().find(|i| self.contains(row, *i));
        let badge = |p: &str| {
            let badges = [El::RouteBadge, El::RouteToll, El::RouteActive];
            let p = fold(p);
            badges.iter().any(|el| {
                let label = self.labels.get(*el);
                label.text.contains(&p) || label.words.iter().any(|w| has_words(&p, w))
            })
        };
        let named = within(El::RouteVia).map(|i| self.nodes()[i].text.clone());
        let via = named.filter(|t| !t.is_empty()).or_else(|| {
            let is_via = |p: &&String| fold(p).starts_with("via ");
            pieces.iter().find(is_via).cloned().or_else(|| {
                let is_name = |p: &&String| {
                    p.chars().any(char::is_alphabetic)
                        && minutes(p).is_none()
                        && distance(p).is_none()
                        && clock(p).is_none()
                        && !badge(p)
                };
                pieces.iter().find(is_name).cloned()
            })
        });
        let via = via.map(|v| match v.get(..4) {
            Some(start) if start.eq_ignore_ascii_case("via ") => v[4..].trim().to_owned(),
            _ => v,
        });
        RouteOption {
            number: 0,
            via,
            minutes: pieces.iter().find_map(|p| minutes(p)),
            distance: pieces.iter().find_map(|p| distance(p)),
            toll: within(El::RouteToll).is_some() || pieces.iter().any(|p| is_price(p)),
            active: within(El::RouteActive).is_some()
                || self.inside(row).iter().any(|i| self.nodes()[*i].checked),
        }
    }

    /// The places a search found: the texts of every entry of the list. Android
    /// calls a list scrollable only while it is longer than the screen. So a
    /// short one is known by its class, or else its entries by their place after
    /// the search field.
    pub fn results(&self) -> Vec<Row<Vec<String>>> {
        let is_list = |i: &usize| {
            let node = &self.nodes()[*i];
            let named = ["RecyclerView", "ListView"];
            !self.hidden[*i] && (node.scrollable || named.iter().any(|c| node.class.contains(c)))
        };
        let lists = (0..self.nodes().len()).filter(is_list);
        if let Some(list) = lists.max_by_key(|i| self.inside(*i).len()) {
            let rows = self.entries(list);
            if !rows.is_empty() {
                return rows;
            }
        }
        let Some(field) = self.search_field() else {
            return Vec::new();
        };
        let top = |i: usize| self.nodes()[i].bounds[1];
        let mut rows = self.entries(0);
        // One text alone may be a button or a category.
        rows.retain(|r| r.node > field && top(r.node) >= top(field) && r.what.len() >= 2);
        rows
    }

    /// The outermost elements to press in `list`, without known buttons and
    /// adverts.
    fn entries(&self, list: usize) -> Vec<Row<Vec<String>>> {
        let known: Vec<usize> = El::ALL
            .iter()
            .filter(|el| el.is_button())
            .flat_map(|el| self.hits(*el))
            .chain(self.hits(El::Advert))
            .collect();
        let mut rows = Vec::new();
        for i in self.inside(list) {
            let node = &self.nodes()[i];
            // An entry may hold smaller buttons; the outer one is the entry.
            let mut around = self.chain(i).skip(1).take_while(|o| *o != list);
            let inner = around.any(|o| self.nodes()[o].clickable);
            if i == list || !node.clickable || node.editable || inner || self.hidden[i] {
                continue;
            }
            let what = self.pieces(i);
            if !what.is_empty() && !known.iter().any(|k| self.contains(i, *k)) {
                rows.push(Row { node: i, what });
            }
        }
        rows
    }

    /// The switch of a setting. `None` when its state is not told: a press
    /// turns it over, whatever it is.
    pub fn switch(&self, el: El) -> Result<Option<Switch>, ServiceError> {
        let hits = self.hits(el);
        let label = match hits[..] {
            [] => return Ok(None),
            [one] => one,
            // The row may repeat the words of the label inside it.
            _ => *hits
                .iter()
                .max_by_key(|i| self.chain(**i).count())
                .unwrap_or(&hits[0]),
        };
        if hits.iter().any(|i| !self.contains(*i, label)) {
            return Err(unclear(el));
        }
        let avoid = [El::AvoidTolls, El::AvoidHighways, El::AvoidFerries];
        let others: Vec<usize> = avoid
            .iter()
            .filter(|o| **o != el)
            .flat_map(|o| self.hits(*o))
            .collect();
        for row in self.chain(label).take(ROW_LEVELS) {
            let inside = self.inside(row);
            if inside.iter().any(|i| others.contains(i)) {
                break;
            }
            let class = |i: &usize| {
                let class = &self.nodes()[*i].class;
                ["Switch", "CheckBox", "ToggleButton"]
                    .iter()
                    .any(|c| class.contains(c))
            };
            let switches: Vec<usize> = inside.iter().copied().filter(class).collect();
            let says = |el: El| self.hits(el).iter().any(|i| inside.contains(i));
            let checked = inside.iter().any(|i| self.nodes()[*i].checked);
            let on = match (switches.len(), says(El::SwitchOn), says(El::SwitchOff)) {
                (1, _, _) => checked,
                (0, true, false) => true,
                (0, false, true) => false,
                (0, false, false) if checked => true,
                (0, false, false) => continue,
                _ => return Err(unclear(el)),
            };
            let node = self.target(switches.first().copied().unwrap_or(label));
            // Around the row is something else.
            if !self.contains(row, node) && self.inside(node).iter().any(|i| others.contains(i)) {
                return Err(unclear(el));
            }
            return Ok(Some(Switch { node, on }));
        }
        Ok(None)
    }

    /// All texts, to see whether a screen has changed.
    pub fn texts(&self) -> &[(String, String)] {
        &self.folded
    }
}

fn unclear(el: El) -> ServiceError {
    ServiceError::Backend(format!(
        "more than one element in Waze looks like {}; nothing was pressed there",
        el.name()
    ))
}

/// The words stand in the text one after the other, as whole words.
pub(super) fn has_words(text: &str, words: &str) -> bool {
    text.match_indices(words).any(|(at, found)| {
        let before = text[..at].chars().next_back();
        let after = text[at + found.len()..].chars().next();
        let part = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        !part(before) && !part(after)
    })
}

/// "report (4)", "report 4s" and "report 4" without the number.
fn without_count(text: &str) -> &str {
    let rest = text.trim_end_matches(')').trim_end_matches('s');
    let short = rest.trim_end_matches(|c: char| c.is_ascii_digit());
    if short.len() == rest.len() {
        return text;
    }
    short.trim_end_matches(['(', ' '])
}

/// The pieces of a line such as "18 min · 12 mi" or "Best, 18 min, via I-35".
fn split(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\u{b7}', '\u{2022}', '|', '\n'])
        .flat_map(|p| p.split(", "))
        .map(|p| p.trim().trim_matches(['(', ')']).trim())
        .filter(|p| !p.is_empty())
}

/// "18 min", "1 h 5 min", "1:05 h", "2 hr".
fn minutes(text: &str) -> Option<u32> {
    let text = fold(text);
    if let Some((clock, unit)) = text.split_once(' ')
        && let Some((h, m)) = clock.split_once(':')
    {
        let known = matches!(unit, "h" | "hr" | "hrs") && m.len() == 2;
        let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
        return (known && h < 100 && m < 60).then_some(h * 60 + m);
    }
    let compact: String = text.chars().filter(|c| *c != ' ').collect();
    let mut rest = compact.as_str();
    let mut total = 0;
    let mut hours = false;
    while !rest.is_empty() {
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let number: u32 = rest[..digits].parse().ok().filter(|n| *n < 6000)?;
        rest = &rest[digits..];
        let unit = rest.len() - rest.trim_start_matches(char::is_alphabetic).len();
        total += match &rest[..unit] {
            "h" | "hr" | "hrs" | "hour" | "hours" if !hours => {
                hours = true;
                number * 60
            }
            "min" | "mins" | "minute" | "minutes" => number,
            // Alone this would be metres.
            "m" if hours => number,
            _ => return None,
        };
        rest = &rest[unit..];
    }
    (!compact.is_empty()).then_some(total)
}

/// "12 mi", as it is written.
fn distance(text: &str) -> Option<String> {
    let folded = fold(text);
    let unit = folded.trim_start_matches(|c: char| c.is_ascii_digit() || ".,".contains(c));
    let known = ["mi", "mile", "miles", "ft", "feet", "yd", "km", "m"].contains(&unit.trim());
    (known && folded.starts_with(|c: char| c.is_ascii_digit())).then(|| text.trim().to_owned())
}

/// "9:02 PM" out of "ETA 9:02 PM".
fn clock(text: &str) -> Option<String> {
    let text = text.trim();
    let text = match text.get(..4) {
        Some(start) if start.eq_ignore_ascii_case("eta ") => text[4..].trim(),
        _ => text,
    };
    let folded = fold(text);
    let time = folded.trim_end_matches(['a', 'p', 'm', '.', ' ']);
    let half = &folded[time.len()..];
    let half: String = half.chars().filter(|c| c.is_alphabetic()).collect();
    let (h, m) = time.split_once(':')?;
    let good = matches!(half.as_str(), "" | "am" | "pm")
        && m.len() == 2
        && h.len() <= 2
        && h.parse::<u8>().is_ok_and(|h| h < 24)
        && m.parse::<u8>().is_ok_and(|m| m < 60);
    good.then(|| text.to_owned())
}

fn is_price(text: &str) -> bool {
    text.chars().any(|c| c.is_ascii_digit()) && text.starts_with(['$', '\u{20ac}', '\u{a3}'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_distances_are_read() {
        assert_eq!(minutes("18 min"), Some(18));
        assert_eq!(minutes("1 h 5 min"), Some(65));
        assert_eq!(minutes("1h 5m"), Some(65));
        assert_eq!(minutes("1:05 h"), Some(65));
        assert_eq!(minutes("2 hr"), Some(120));
        for no in [
            "",
            "18",
            "130 m",
            "9:02 PM",
            "3 min ago",
            "min",
            "I-35 N",
            "99999999999 min",
        ] {
            assert_eq!(minutes(no), None, "{no}");
        }
        assert_eq!(distance("1,204.5 mi").as_deref(), Some("1,204.5 mi"));
        assert_eq!(distance("130 m").as_deref(), Some("130 m"));
        for no in ["18 min", "mi", "12", "5 Main St"] {
            assert_eq!(distance(no), None, "{no}");
        }
        assert_eq!(clock("ETA 9:02 PM").as_deref(), Some("9:02 PM"));
        assert_eq!(clock("21:02").as_deref(), Some("21:02"));
        for no in ["1:05 h", "9:2", "31:00", "noon"] {
            assert_eq!(clock(no), None, "{no}");
        }
    }

    #[test]
    fn a_countdown_does_not_hide_a_button() {
        for text in ["report (4)", "report 4", "report 4s", "report (4s)"] {
            assert_eq!(without_count(text), "report");
        }
        assert_eq!(without_count("reports"), "reports");
    }

    #[test]
    fn words_are_whole_words() {
        assert!(has_words("has tolls", "tolls"));
        assert!(!has_words("tolling rd", "toll"));
        assert!(has_words("thanks! you helped nearby", "thanks! you helped"));
    }
}
