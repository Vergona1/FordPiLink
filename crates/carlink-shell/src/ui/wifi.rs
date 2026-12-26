//! Settings, Wi-Fi: the switch and the networks, a page for one of them, and the
//! page that takes a password, as on the phone.
//!
//! What is typed stays here until the network was joined or the page is left, so a
//! typing error does not cost the whole password. It is never logged.

use std::fmt;

use egui::{Align2, Color32, Rect, Ui};

use carlink_core::ShellCommand;
use carlink_core::wifi::{
    MAX_NAME_BYTES, PASSWORD_CHARS, WifiCommand, WifiLock, WifiNetwork, WifiPassword, WifiState,
    WifiTrouble,
};

use crate::app::{ShellApp, UiAction};
use crate::icons::IconKind;
use crate::keyboard::Keyboard;
use crate::layout::Layout;
use crate::screen::Screen;
use crate::screen::grid::{Pen, area, around, letters};
use crate::sizes::playing;
use crate::sizes::settings::{GROUP_RADIUS, NAME, ROW};
use crate::sizes::{BODY, CONTROL, HEADING, MAIN_TOUCH, MIN_TEXT, TOUCH_GAP, frame};
use crate::theme::Palette;
use crate::ui::roll::{Frame, List, Lying, TOP_BAR};
use crate::ui::search::rows;
use crate::ui::settings::{End, FIRST, Group, INSET, column};
use crate::ui::widgets::{self, Look};

/// How often the daemon hears that the list is on the screen, ms. Only then it looks
/// around although a network is joined.
const LOOK_MS: u64 = 5_000;
/// Height of the words above a group.
const HEADING_HIGH: f32 = 76.0;
/// The signs of a row.
const SIGN: f32 = 44.0;
const LOCK: f32 = 34.0;
/// Width of the buttons on the page of a network.
const BUTTON: f32 = 460.0;
/// Width of "Show" beside a password, and the height of a field.
const SHOW: f32 = 170.0;
pub(super) const FIELD_HIGH: f32 = 78.0;

/// Where one is in the Wi-Fi settings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum WifiPage {
    /// The switch and the networks.
    #[default]
    List,
    /// One network.
    Network(String),
    /// The password of this network.
    Password(String),
    /// A network that does not say its name.
    Other,
}

/// The Wi-Fi settings: the page, and what is typed on it.
#[derive(Default)]
pub(crate) struct WifiView {
    page: WifiPage,
    /// The name of a hidden network.
    name: String,
    password: String,
    /// The password can be read.
    shown: bool,
    /// The keyboard writes the password and not the name.
    on_password: bool,
    /// The network of this page was asked for.
    asked: bool,
    /// When the daemon last heard that the list is open.
    looked_ms: Option<u64>,
}

/// Without what was typed.
impl fmt::Debug for WifiView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WifiView")
            .field("page", &self.page)
            .field("typed", &(self.name.len(), self.password.len()))
            .field("shown", &self.shown)
            .field("on_password", &self.on_password)
            .field("asked", &self.asked)
            .finish_non_exhaustive()
    }
}

impl WifiView {
    /// Opens a page. Nothing that was typed goes along.
    fn go(&mut self, page: WifiPage) {
        self.on_password = matches!(page, WifiPage::Password(_));
        self.page = page;
        self.name.clear();
        self.wipe();
        self.shown = false;
        self.asked = false;
    }

    fn wipe(&mut self) {
        // Its memory is wiped with it.
        drop(WifiPassword::new(std::mem::take(&mut self.password)));
    }

    /// The daemon hears again that the list is open.
    pub(crate) fn look_again(&mut self) {
        self.looked_ms = None;
    }

    /// How many steps inside, and the name of the place.
    pub(crate) fn place(&self) -> (usize, String) {
        match &self.page {
            WifiPage::List => (0, String::new()),
            WifiPage::Network(name) => (1, name.clone()),
            WifiPage::Password(name) => (2, name.clone()),
            WifiPage::Other => (2, String::new()),
        }
    }

    /// The keyboard is on the page.
    pub(crate) fn typing(&self) -> bool {
        matches!(self.page, WifiPage::Password(_) | WifiPage::Other)
    }

    /// The network that the typed password is for.
    fn target(&self) -> Option<&str> {
        match &self.page {
            WifiPage::Password(name) => Some(name),
            WifiPage::Other => Some(&self.name),
            _ => None,
        }
    }

    /// What would be asked for, if it is complete.
    fn wanted(&self) -> Option<WifiCommand> {
        let hidden = self.page == WifiPage::Other;
        let name = self.target()?;
        let fits = !name.is_empty() && name.len() <= MAX_NAME_BYTES;
        let password = WifiPassword::new(self.password.as_str());
        // A hidden network can be an open one.
        let open = hidden && self.password.is_empty();
        (fits && (open || password.is_possible())).then(|| WifiCommand::Join {
            name: name.to_owned(),
            password: (!open).then_some(password),
            hidden,
        })
    }
}

/// Why a network could not be joined, in a word or two.
pub(crate) const fn trouble_words(trouble: WifiTrouble) -> &'static str {
    match trouble {
        WifiTrouble::WrongPassword => "Wrong password",
        WifiTrouble::OutOfRange => "Out of range",
        WifiTrouble::NoAddress => "The router did not answer",
        WifiTrouble::Unsupported => "Not possible here",
        WifiTrouble::Failed => "Did not work",
    }
}

/// The same with what helps.
const fn trouble_help(trouble: WifiTrouble) -> &'static str {
    match trouble {
        WifiTrouble::WrongPassword => "Wrong password. Check it and try again.",
        WifiTrouble::OutOfRange => "This network is out of range. Move closer and try again.",
        WifiTrouble::NoAddress => {
            "The router did not answer. It may still be starting. Try again in a minute."
        }
        WifiTrouble::Unsupported => UNSUPPORTED,
        WifiTrouble::Failed => "That did not work. Try again.",
    }
}

const UNSUPPORTED: &str = "The car cannot join this kind of network.";
const PARK: &str = "Stop the car to type the password.";
const WRONG_SAVED: &str = "The saved password did not work. Try again, or type a new one.";
const PARK_WRONG: &str =
    "The saved password did not work. Try again, or stop the car to type a new one.";
const NO_INTERNET: &str = "No internet yet";

/// A password has to be typed before this network can be joined. For a known one the
/// saved password is tried first, whatever went wrong the last time.
fn needs_password(network: &WifiNetwork) -> bool {
    network.lock == WifiLock::Password && !network.known
}

/// One that hides can be there all the same.
fn in_range(network: &WifiNetwork) -> bool {
    network.bars > 0 || network.hidden
}

/// A part of the list, from the top.
enum Part<'a> {
    /// The switch, and the network in use below it.
    Top(Option<WifiNetwork>),
    Heading(&'static str),
    /// Networks, and after them the way to a hidden one if `other`.
    Networks(Vec<&'a WifiNetwork>, bool),
}

impl Part<'_> {
    fn high(&self) -> f32 {
        match self {
            Self::Top(joined) => ROW * (1 + usize::from(joined.is_some())) as f32,
            Self::Heading(_) => HEADING_HIGH,
            Self::Networks(all, other) => ROW * (all.len() + usize::from(*other)) as f32,
        }
    }
}

/// The list as it is shown for a state.
fn parts(state: &WifiState) -> Vec<Part<'_>> {
    let joined = state.joined.as_ref().filter(|_| state.on).map(|name| {
        let known = state.network(name).cloned();
        known.unwrap_or_else(|| WifiNetwork {
            name: name.clone(),
            bars: 3,
            known: true,
            ..WifiNetwork::default()
        })
    });
    let mut parts = vec![Part::Top(joined)];
    if !state.on || !state.available {
        return parts;
    }
    let rest = state.networks.iter();
    let rest = rest.filter(|n| state.joined.as_ref() != Some(&n.name));
    let (known, other): (Vec<_>, Vec<_>) = rest.partition(|n| n.known);
    if !known.is_empty() {
        parts.push(Part::Heading("My networks"));
        parts.push(Part::Networks(known, false));
    }
    parts.push(Part::Heading(if state.looked {
        "Other networks"
    } else {
        "Looking for networks"
    }));
    parts.push(Part::Networks(other, true));
    parts
}

/// The sign of how strong a network is.
fn strength(pen: &Pen<'_>, cx: f32, cy: f32, bars: u8) {
    let faint = pen.p.text_dim.gamma_multiply(0.35);
    pen.icon(IconKind::Wifi, cx, cy, SIGN, faint);
    let lit = match bars {
        0 => return,
        1 => IconKind::WifiWeak,
        2 => IconKind::WifiFair,
        _ => IconKind::Wifi,
    };
    pen.icon(lit, cx, cy, SIGN, pen.p.text);
}

/// The row of a network. All of it leads to its page.
fn network_row(
    pen: &Pen<'_>,
    list: &Lying,
    r: Rect,
    state: &WifiState,
    network: &WifiNetwork,
) -> bool {
    let p = &pen.p;
    let name = &network.name;
    let joined = state.joined.as_ref() == Some(name);
    let response = list.reach(r).map(|part| pen.hit(part, ("wifi", name)));
    if let Some(response) = &response {
        pen.press(r, GROUP_RADIUS, response);
    }
    let (mut x, cy) = (r.left() + INSET, r.center().y);
    let mut right = r.right() - INSET;
    pen.leads_on(right - 8.0, cy, p.text_dim);
    right -= 40.0;
    if network.bars > 0 {
        strength(pen, right - SIGN / 2.0, cy, network.bars);
        right -= SIGN + 14.0;
        if network.lock != WifiLock::Open {
            pen.icon(IconKind::Lock, right - LOCK / 2.0, cy, LOCK, p.text_dim);
        }
        // Without a lock its place stays free, so that the names end alike.
        right -= LOCK + 20.0;
    }
    if joined {
        pen.icon(IconKind::Check, x + SIGN / 2.0, cy, SIGN, p.accent);
        x += SIGN + 18.0;
    }
    let below = below(state, network);
    let (left, room) = (Align2::LEFT_CENTER, right - x);
    match below {
        Some((words, ink)) => {
            pen.text(x, cy - 20.0, left, name, NAME, p.text, room);
            pen.text(x, cy + 24.0, left, words, MIN_TEXT, ink(p), room);
        }
        None => pen.text(x, cy, left, name, NAME, p.text, room),
    }
    response.is_some_and(|r| r.clicked())
}

type Ink = fn(&Palette) -> Color32;

/// The second line of a network, if there is something to say.
fn below(state: &WifiState, network: &WifiNetwork) -> Option<(&'static str, Ink)> {
    let quiet: Ink = |p| p.text_dim;
    let bad: Ink = |p| p.warning;
    if state.joining.as_ref() == Some(&network.name) {
        return Some(("Joining…", quiet));
    }
    if state.joined.as_ref() == Some(&network.name) {
        return (state.online == Some(false)).then_some((NO_INTERNET, quiet));
    }
    if let Some(trouble) = state.trouble(&network.name) {
        return Some((trouble_words(trouble), bad));
    }
    (network.bars == 0).then_some(("Not in range", quiet))
}

impl ShellApp {
    pub(crate) fn draw_wifi(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let pen = &Pen::new(ui, l, p);
        if pen.back_circle() {
            a.push(UiAction::Back);
        }
        match self.wifi.page.clone() {
            WifiPage::List => self.draw_wifi_list(pen, a),
            WifiPage::Network(name) => self.draw_wifi_network(pen, a, &name),
            WifiPage::Password(name) => self.draw_wifi_typing(pen, l, Some(&name), now_ms),
            WifiPage::Other => self.draw_wifi_typing(pen, l, None, now_ms),
        }
    }

    fn draw_wifi_list(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let r = column(pen);
        pen.title("Wi-Fi", true, r.right());
        let state = self.state.wifi.clone();
        let parts = parts(&state);
        let head = parts.iter().map(Part::high).sum::<f32>();
        let frame = Frame {
            head,
            ..Frame::down(pen, r.left(), TOP_BAR, FIRST)
        };
        let list = self.roll_page(pen, frame, true);
        let ink = &pen.clipped(list.seen);
        let mut top = list.top;
        let mut tapped = None;
        for part in &parts {
            let next = top + part.high();
            // What nobody sees costs nothing.
            if next >= list.seen.top() && top <= list.seen.bottom() {
                match part {
                    Part::Top(joined) => {
                        let count = 1 + usize::from(joined.is_some());
                        let mut group = Group::lying(ink, list, top, count);
                        let hint = match (state.available, state.on, joined) {
                            (false, ..) => Some("Not ready yet"),
                            (_, false, _) => Some("Comes back on at the next start"),
                            (_, _, None) if state.joining.is_none() => {
                                Some("Joins a network it knows by itself")
                            }
                            _ => None,
                        };
                        let end = End::Switch(state.on);
                        if group.row(ink, "Wi-Fi", hint, end, state.available) {
                            let set = WifiCommand::SetOn { on: !state.on };
                            a.push(UiAction::Send(ShellCommand::Wifi(set)));
                        }
                        if let Some(network) = joined
                            && network_row(ink, &list, group.place(), &state, network)
                        {
                            tapped = Some(network.clone());
                        }
                    }
                    Part::Heading(words) => {
                        let (x, y) = (r.left() + INSET, next - 26.0);
                        let (align, room) = (Align2::LEFT_CENTER, r.width() - INSET * 2.0);
                        ink.text(x, y, align, words, BODY, ink.p.text_dim, room);
                    }
                    Part::Networks(all, other) => {
                        let count = all.len() + usize::from(*other);
                        let mut group = Group::lying(ink, list, top, count);
                        for network in all {
                            if network_row(ink, &list, group.place(), &state, network) {
                                tapped = Some((*network).clone());
                            }
                        }
                        if *other && group.row(ink, "Other…", None, End::Leads(""), true) {
                            self.open_wifi_typing(WifiPage::Other);
                        }
                    }
                }
            }
            top = next;
        }
        if let Some(network) = tapped {
            if needs_password(&network) && self.state.gates.keyboard_allowed {
                self.open_wifi_typing(WifiPage::Password(network.name));
            } else {
                self.open_wifi_page(WifiPage::Network(network.name));
            }
        }
    }

    fn open_wifi_page(&mut self, page: WifiPage) {
        self.wifi.go(page);
        self.forgets = None;
        self.guard.note_page(self.motion.now());
    }

    fn open_wifi_typing(&mut self, page: WifiPage) {
        self.open_wifi_page(page);
        self.keyboard = Keyboard::new();
        self.repeat.release();
    }

    /// Forget, Join, and how it stands.
    fn draw_wifi_network(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, name: &str) {
        let r = column(pen);
        pen.title(name, true, r.right());
        let state = self.state.wifi.clone();
        let network = state.network(name).cloned().unwrap_or(WifiNetwork {
            name: name.to_owned(),
            known: state.joined.as_deref() == Some(name),
            ..WifiNetwork::default()
        });
        let joined = state.joined.as_deref() == Some(name);
        let joining = state.joining.as_deref() == Some(name);
        let trouble = state.trouble(name).filter(|_| !joining && !joined);

        let mut group = Group::new(pen, FIRST, 2);
        let status = match () {
            () if joining => End::Value("Joining…"),
            () if joined && state.online == Some(false) => End::Value(NO_INTERNET),
            () if joined => End::Value("Joined"),
            () if trouble.is_some() => End::Trouble(trouble.map_or("", trouble_words)),
            () if network.bars == 0 => End::Value("Not in range"),
            () => End::Value("Not joined"),
        };
        group.row(pen, "Status", None, status, false);
        let lock = match network.lock {
            WifiLock::Open => "No password",
            WifiLock::Password => "With a password",
            WifiLock::Unsupported => "Not possible here",
        };
        group.row(pen, "Security", None, End::Value(lock), false);

        let mut top = FIRST + ROW * 2.0 + frame::GROUP_GAP;
        let mut left = r.left();
        let mut hint = trouble.map(trouble_help);
        if network.lock == WifiLock::Unsupported {
            hint = Some(UNSUPPORTED);
        } else if !joined {
            let types = needs_password(&network);
            let keys = self.state.gates.keyboard_allowed;
            if types && !keys {
                hint = Some(PARK);
            }
            let width = BUTTON.min((r.width() - TOUCH_GAP) / 2.0);
            let button = area(left, top, width, MAIN_TOUCH);
            let free = !joining && in_range(&network) && (keys || !types);
            let words = if joining { "Joining…" } else { "Join" };
            if pen.button(button, words, None, Look::Primary, free) {
                if types {
                    self.open_wifi_typing(WifiPage::Password(name.to_owned()));
                } else {
                    self.join_wifi(WifiCommand::Join {
                        name: name.to_owned(),
                        password: None,
                        hidden: false,
                    });
                }
            }
            left += width + TOUCH_GAP;
        } else if state.online == Some(false) {
            hint = Some("The router may still be starting. The car stays joined and tries again.");
        }
        if network.known {
            let width = BUTTON.min((r.width() - TOUCH_GAP) / 2.0);
            let button = area(left, top, width, MAIN_TOUCH);
            let id = format!("wifi:{name}");
            if self.forget(pen, button, "Forget", "network", &id) {
                let forget = WifiCommand::Forget {
                    name: name.to_owned(),
                };
                a.push(UiAction::Send(ShellCommand::Wifi(forget)));
                self.open_wifi_page(WifiPage::List);
            }
        }
        // The saved password may be the old one.
        let renew = network.known && trouble == Some(WifiTrouble::WrongPassword);
        if renew {
            top += MAIN_TOUCH + TOUCH_GAP;
            let button = area(r.left(), top, BUTTON.min(r.width()), MAIN_TOUCH);
            let keys = self.state.gates.keyboard_allowed;
            let words = "New password";
            if pen.button(
                button,
                words,
                None,
                Look::Normal,
                keys && in_range(&network),
            ) {
                self.open_wifi_typing(WifiPage::Password(name.to_owned()));
            }
            hint = Some(if keys { WRONG_SAVED } else { PARK_WRONG });
        }
        if let Some(hint) = hint {
            let top = top + MAIN_TOUCH + 28.0;
            let words = area(r.left() + INSET, top, r.width() - INSET * 2.0, 110.0);
            pen.paragraph(words, hint, BODY, pen.p.text_dim);
        }
    }

    /// The daemon answers in a moment, and meanwhile the screen says so.
    fn join_wifi(&mut self, command: WifiCommand) {
        if let WifiCommand::Join { name, .. } = &command {
            self.state.wifi.joining = Some(name.clone());
            self.state.wifi.failed = None;
        }
        self.wifi.asked = true;
        self.send(ShellCommand::Wifi(command));
    }

    /// The password of a network. Without a name it is a hidden one, whose name is
    /// typed first.
    fn draw_wifi_typing(&mut self, pen: &Pen<'_>, l: &Layout, name: Option<&str>, now_ms: u64) {
        let geometry = rows::field_screen(l);
        let bar = pen.g.back(geometry.field);
        let left = playing::BACK_C.x + playing::BACK / 2.0 + 24.0;
        let cy = playing::BACK_C.y;
        let row =
            |cy: f32, left: f32| area(left, cy - FIELD_HIGH / 2.0, bar.right() - left, FIELD_HIGH);
        let keyboard = pen.g.back(geometry.keyboard);
        let state = &self.state.wifi;
        let target = self.wifi.target().unwrap_or_default();
        let joining = !target.is_empty() && state.joining.as_deref() == Some(target);
        let trouble = state.trouble(target).filter(|_| self.wifi.asked);
        let long = self.wifi.password.chars().count();

        // The words between the field and the keys.
        let mut top = frame::TOP;
        let mut second = None;
        if name.is_none() {
            second = Some(row(top + FIELD_HIGH / 2.0, bar.left()));
            top += FIELD_HIGH + TOUCH_GAP;
        }
        let (words, ink) = if joining {
            ("Joining…", pen.p.text)
        } else if let Some(trouble) = trouble {
            (trouble_help(trouble), pen.p.warning)
        } else if !self.wifi.password.is_ascii() {
            (
                "A Wi-Fi password cannot have this character.",
                pen.p.warning,
            )
        } else if name.is_none() && self.wifi.name.is_empty() {
            (
                "Type the name of the network, as its router has it.",
                pen.p.text_dim,
            )
        } else if name.is_none() && long == 0 {
            ("Leave the password empty if there is none.", pen.p.text_dim)
        } else if long < *PASSWORD_CHARS.start() {
            ("At least 8 characters", pen.p.text_dim)
        } else {
            ("", pen.p.text_dim)
        };
        let (x, room) = (bar.left(), bar.width());
        let free = keyboard.top() - top;
        if let Some(name) = name.filter(|_| free >= 110.0) {
            let title = format!("Password for {name}");
            let align = Align2::LEFT_CENTER;
            pen.bold(x, top + 24.0, align, &title, HEADING, pen.p.text, room);
            top += 66.0;
        }
        if !words.is_empty() && keyboard.top() - top >= 40.0 {
            let mut place = area(x, top, room, keyboard.top() - top);
            if joining {
                let spoke = self.motion.spoke();
                let line = pen.g.text(BODY) / pen.g.px(1.0) * 1.2;
                pen.waiting(x + SIGN / 2.0, top + line / 2.0, SIGN, spoke);
                place.min.x += SIGN + 18.0;
            }
            pen.paragraph(place, words, BODY, ink);
        }

        // The fields. Of a hidden network both can be chosen.
        let first = row(cy, left);
        let on_password = self.wifi.on_password;
        let place = if let Some(second) = second {
            if pen
                .hit(first.expand2(egui::vec2(0.0, 8.0)), "wifi-name")
                .clicked()
            {
                self.wifi.on_password = false;
            }
            field(pen, first, &self.wifi.name, "Network name", !on_password);
            second
        } else {
            first
        };
        let show = area(place.right() - SHOW, cy_of(place) - 45.0, SHOW, 90.0);
        let words = if self.wifi.shown { "Hide" } else { "Show" };
        let line = Rect::from_min_max(
            place.min,
            egui::pos2(show.left() - TOUCH_GAP, place.bottom()),
        );
        if name.is_none()
            && pen
                .hit(line.expand2(egui::vec2(0.0, 8.0)), "wifi-password")
                .clicked()
        {
            self.wifi.on_password = true;
        }
        let dots;
        let text = if self.wifi.shown {
            &self.wifi.password
        } else {
            dots = "•".repeat(long);
            &dots
        };
        field(pen, line, text, "Password", on_password);
        if pen.button(show, words, None, Look::Normal, long > 0) {
            self.wifi.shown = !self.wifi.shown;
        }

        self.keyboard.confirm = if name.is_none() && !on_password {
            "Next"
        } else {
            "Join"
        };
        self.keyboard.ready = if name.is_none() && !on_password {
            !self.wifi.name.is_empty()
        } else {
            !joining && self.wifi.wanted().is_some()
        };
        // Spaces count in a name as in a password.
        self.keyboard.verbatim = true;
        let keys = self.state.gates.keyboard_allowed;
        let before = self.wifi.password.len();
        let text = if on_password {
            &mut self.wifi.password
        } else {
            &mut self.wifi.name
        };
        let had = text.len();
        let out = widgets::gated_keyboard(
            pen.ui,
            geometry.keyboard,
            &letters(l),
            &pen.p,
            keys,
            &mut self.keyboard,
            &mut self.repeat,
            text,
            now_ms,
        );
        (self.keyboard.verbatim, self.keyboard.ready) = (false, true);
        let most = if on_password {
            *PASSWORD_CHARS.end()
        } else {
            MAX_NAME_BYTES
        };
        if text.len() > most {
            text.truncate(had);
        } else if out.edited {
            self.wifi.asked = false;
        }
        if before > 0 && self.wifi.password.is_empty() {
            self.wifi.shown = false;
        }
        if out.submit {
            if name.is_none() && !on_password {
                self.wifi.on_password = true;
            } else if !joining && let Some(command) = self.wifi.wanted() {
                self.join_wifi(command);
            }
        }
    }

    /// One step back. `false` on the list.
    pub(crate) fn wifi_back(&mut self) -> bool {
        let page = match &self.wifi.page {
            WifiPage::List => return false,
            WifiPage::Password(name) if self.state.wifi.network(name).is_some_and(|n| n.known) => {
                WifiPage::Network(name.clone())
            }
            _ => WifiPage::List,
        };
        self.open_wifi_page(page);
        true
    }

    /// Tells the daemon that the networks are on the screen, leaves the keyboard when
    /// it may not be used or is done, and forgets what was typed when the screen goes.
    pub(crate) fn watch_wifi(&mut self, now_ms: u64) {
        let here = self.stack.current() == Screen::Wifi;
        if !here || !self.centre_is_ours() {
            if self.wifi.page != WifiPage::List && (!here || self.wifi.typing()) {
                self.wifi.go(WifiPage::List);
            }
            self.wifi.look_again();
            return;
        }
        let due = self.wifi.looked_ms;
        if due.is_none_or(|at| now_ms.saturating_sub(at) >= LOOK_MS) && self.state.ready() {
            self.wifi.looked_ms = Some(now_ms);
            self.send(ShellCommand::Wifi(WifiCommand::Look));
        }
        let Some(name) = self.wifi.target().map(str::to_owned) else {
            return;
        };
        let state = &self.state.wifi;
        let joined =
            self.wifi.asked && state.joining.is_none() && state.joined.as_ref() == Some(&name);
        if joined {
            self.open_wifi_page(WifiPage::List);
            self.list = List::default();
        } else if !self.state.gates.keyboard_allowed {
            let page = match &self.wifi.page {
                WifiPage::Password(name) => WifiPage::Network(name.clone()),
                _ => WifiPage::List,
            };
            self.open_wifi_page(page);
        }
    }

    /// One of the pages for the tests and pictures of the demo.
    pub(crate) fn show_wifi_page(&mut self, name: &str) -> bool {
        let Some(name) = name.strip_prefix("wifi") else {
            return false;
        };
        self.open(Screen::Wifi);
        let state = &mut self.state.wifi;
        let new = "Blue Door";
        let known = "Cabin by the Lake";
        match name {
            "" => {}
            "-off" => {
                *state = WifiState {
                    available: true,
                    online: Some(false),
                    ..WifiState::default()
                };
            }
            "-old-password" | "-old-password-moving" => {
                state.failed = Some(("Demo Phone".into(), WifiTrouble::WrongPassword));
                self.state.gates.keyboard_allowed = !name.ends_with("moving");
                self.wifi.go(WifiPage::Network("Demo Phone".into()));
            }
            "-alone" => {
                state.joined = None;
                state.online = None;
                state.looked = false;
                state.networks.retain(|n| n.known);
                for network in &mut state.networks {
                    network.bars = 0;
                }
            }
            "-no-internet" => state.online = Some(false),
            "-joined" => {
                let name = state.joined.clone().unwrap_or_default();
                self.wifi.go(WifiPage::Network(name));
            }
            "-network" => self.wifi.go(WifiPage::Network(known.into())),
            "-moving" => {
                self.state.gates.keyboard_allowed = false;
                self.wifi.go(WifiPage::Network(new.into()));
            }
            "-password" | "-wrong" | "-typed" | "-joining" => {
                self.open_wifi_typing(WifiPage::Password(new.into()));
                let words = "correct horse battery staple, and then some";
                let long = if name == "-password" { 0 } else { words.len() };
                self.wifi.password = words[..long].into();
                self.wifi.shown = name == "-typed";
                self.wifi.asked = matches!(name, "-wrong" | "-joining");
                let state = &mut self.state.wifi;
                if name == "-wrong" {
                    state.failed = Some((new.into(), WifiTrouble::WrongPassword));
                } else if name == "-joining" {
                    state.joining = Some(new.into());
                }
            }
            "-other" => self.open_wifi_typing(WifiPage::Other),
            _ => return false,
        }
        // As the daemon tells it: the dock shows it too.
        let (joined, online) = (self.state.wifi.joined.clone(), self.state.wifi.online);
        if let Some(settings) = &mut self.state.settings {
            (settings.wifi_ssid, settings.online) = (joined, online);
        }
        true
    }
}

fn cy_of(r: Rect) -> f32 {
    r.center().y
}

/// A field with what is typed, its end in sight, and a cursor if it is `chosen`.
pub(super) fn field(pen: &Pen<'_>, r: Rect, typed: &str, hint: &str, chosen: bool) {
    let (p, radius, cy) = (&pen.p, FIELD_HIGH / 2.0, r.center().y);
    let shown = around(r.center().x, cy, r.width(), FIELD_HIGH);
    pen.fill(shown, radius, p.raised);
    pen.edge(shown, radius);
    let (x, start) = (shown.left() + 34.0, Align2::LEFT_CENTER);
    let room = shown.right() - 34.0 - x;
    let size = pen.g.text(CONTROL);
    let text = widgets::fit_tail(&pen.painter, typed, size, pen.g.px(room));
    let mut after = 0.0;
    if text.is_empty() {
        let x = if chosen { x + 8.0 } else { x };
        pen.text(x, cy, start, hint, CONTROL, p.text_dim, room);
    } else {
        pen.text(x, cy, start, &text, CONTROL, p.text, room + 2.0);
        after = pen.width(&text, CONTROL) + 4.0;
    }
    if chosen {
        pen.fill(around(x + after, cy, 3.0, 44.0), 1.5, p.accent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::testing::{demo, take_targets, tap};

    const SIZES: [(u32, u32); 3] = [(800, 480), (1334, 882), (1920, 882)];

    /// Keys of the letters, by their number.
    const Q: &str = "(\"key\", 0)";
    const BACKSPACE: &str = "(\"key\", 27)";
    const GO: &str = "(\"key\", 32)";

    /// The targets of the page, or with a place the actions of a tap there.
    fn touch(app: &mut ShellApp, size: (u32, u32), at: egui::Pos2) -> Vec<UiAction> {
        let l = app.layout(size.0, size.1);
        let palette = app.palette();
        take_targets();
        tap(&l, at, |ui, a| app.draw_wifi(ui, &l, &palette, a, 0))
    }

    fn targets(app: &mut ShellApp, size: (u32, u32)) -> Vec<(Rect, String)> {
        touch(app, size, egui::pos2(-9.0, -9.0));
        take_targets()
    }

    fn press(app: &mut ShellApp, size: (u32, u32), what: &str) {
        for roll in [false, true] {
            if roll {
                app.list.put(9_999.0);
            }
            let all = targets(app, size);
            if let Some((r, _)) = all.iter().find(|(_, name)| name.contains(what)) {
                let at = r.center();
                for action in touch(app, size, at) {
                    app.apply(action);
                }
                let now = app.now_ms();
                app.pump(now);
                return;
            }
        }
        panic!("no {what}");
    }

    fn joins(app: &ShellApp) -> Vec<&WifiCommand> {
        let all = app.sent.iter().filter_map(|c| match c {
            ShellCommand::Wifi(command) if *command != WifiCommand::Look => Some(command),
            _ => None,
        });
        all.collect()
    }

    fn wifi() -> ShellApp {
        let mut app = demo();
        app.set_clock(1_000);
        app.pump(1_000);
        app.open(Screen::Wifi);
        app.pump(1_000);
        app
    }

    fn network(name: &str, bars: u8, lock: WifiLock, known: bool) -> WifiNetwork {
        WifiNetwork {
            name: name.into(),
            bars,
            lock,
            known,
            hidden: false,
        }
    }

    #[test]
    fn the_list_is_told_to_the_daemon_only_while_it_is_seen() {
        let mut app = wifi();
        let looks = |app: &ShellApp| {
            let look = ShellCommand::Wifi(WifiCommand::Look);
            app.sent.iter().filter(|c| **c == look).count()
        };
        assert_eq!(looks(&app), 1);
        app.pump(1_100);
        assert_eq!(looks(&app), 1);
        app.pump(1_000 + LOOK_MS);
        assert_eq!(looks(&app), 2);
        app.apply(UiAction::Home);
        app.pump(60_000);
        assert_eq!(looks(&app), 2);
        app.open(Screen::Wifi);
        app.pump(60_001);
        assert_eq!(looks(&app), 3);
    }

    #[test]
    fn a_network_with_a_password_is_joined_by_typing_it() {
        for size in SIZES {
            let mut app = wifi();
            press(&mut app, size, "Blue Door");
            assert_eq!(app.wifi.page, WifiPage::Password("Blue Door".into()));
            // Seven characters are none.
            app.wifi.password = "1234567".into();
            press(&mut app, size, GO);
            assert!(joins(&app).is_empty());
            press(&mut app, size, Q);
            assert_eq!(app.wifi.password, "1234567q");
            press(&mut app, size, GO);
            let wanted = WifiCommand::Join {
                name: "Blue Door".into(),
                password: Some(WifiPassword::new("1234567q")),
                hidden: false,
            };
            assert_eq!(joins(&app), [&wanted]);
            assert_eq!(app.state.wifi.joining.as_deref(), Some("Blue Door"));
            // A second tap asks for nothing.
            press(&mut app, size, GO);
            assert_eq!(joins(&app).len(), 1);
            assert!(app.motion.wait().is_some(), "the sign goes on");
            // Once it is joined the list is back and nothing typed is left.
            app.state.wifi.joining = None;
            app.state.wifi.joined = Some("Blue Door".into());
            app.watch_wifi(1_000);
            assert_eq!(app.wifi.page, WifiPage::List);
            assert!(app.wifi.password.is_empty());
        }
    }

    #[test]
    fn a_wrong_password_can_be_corrected() {
        let mut app = wifi();
        press(&mut app, SIZES[1], "Blue Door");
        app.wifi.password = "not the one".into();
        press(&mut app, SIZES[1], GO);
        app.state.wifi.joining = None;
        app.state.wifi.failed = Some(("Blue Door".into(), WifiTrouble::WrongPassword));
        app.pump(1_000);
        assert_eq!(
            app.wifi.password, "not the one",
            "it is corrected, not typed again"
        );
        assert!(app.wifi.asked);
        press(&mut app, SIZES[1], BACKSPACE);
        assert_eq!(app.wifi.password, "not the on");
        assert!(!app.wifi.asked, "the words about it go with the first key");
    }

    #[test]
    fn a_password_ends_at_63_characters_and_a_name_at_32_bytes() {
        let mut app = wifi();
        app.open_wifi_typing(WifiPage::Other);
        app.wifi.name = "n".repeat(32);
        press(&mut app, SIZES[1], Q);
        assert_eq!(app.wifi.name.len(), 32);
        press(&mut app, SIZES[1], GO);
        app.wifi.password = "p".repeat(63);
        press(&mut app, SIZES[1], Q);
        assert_eq!(app.wifi.password.len(), 63);
        press(&mut app, SIZES[1], GO);
        assert!(matches!(
            joins(&app)[..],
            [WifiCommand::Join { hidden: true, .. }]
        ));
    }

    #[test]
    fn a_hidden_network_can_be_an_open_one() {
        let mut app = wifi();
        press(&mut app, SIZES[1], "Other");
        assert_eq!(app.wifi.page, WifiPage::Other);
        press(&mut app, SIZES[1], GO);
        press(&mut app, SIZES[1], GO);
        assert!(joins(&app).is_empty(), "it has no name");
        press(&mut app, SIZES[1], "wifi-name");
        press(&mut app, SIZES[1], Q);
        press(&mut app, SIZES[1], GO);
        press(&mut app, SIZES[1], GO);
        let wanted = WifiCommand::Join {
            name: "q".into(),
            password: None,
            hidden: true,
        };
        assert_eq!(joins(&app), [&wanted]);
    }

    #[test]
    fn what_was_typed_goes_with_the_page_and_with_the_first_metre() {
        let leave: [fn(&mut ShellApp); 4] = [
            |app| app.apply(UiAction::Back),
            |app| app.apply(UiAction::Home),
            |app| app.state.gates.keyboard_allowed = false,
            |app| app.open(Screen::Phone),
        ];
        for (n, leave) in leave.into_iter().enumerate() {
            let mut app = wifi();
            press(&mut app, SIZES[1], "Blue Door");
            app.wifi.password = "hunter2hunter2".into();
            assert!(!format!("{:?}", app.wifi).contains("hunter2"));
            leave(&mut app);
            app.watch_wifi(1_000);
            assert!(app.wifi.password.is_empty(), "{n}");
            assert!(!app.wifi.typing(), "{n}");
        }
    }

    #[test]
    fn a_moving_car_shows_the_network_and_no_keyboard() {
        let mut app = wifi();
        app.state.gates.keyboard_allowed = false;
        press(&mut app, SIZES[1], "Blue Door");
        assert_eq!(app.wifi.page, WifiPage::Network("Blue Door".into()));
        press(&mut app, SIZES[1], "\"Join\"");
        assert_eq!(app.wifi.page, WifiPage::Network("Blue Door".into()));
        assert!(joins(&app).is_empty());
        // A network without a password needs no keyboard.
        app.apply(UiAction::Back);
        press(&mut app, SIZES[1], "Coffee Place");
        press(&mut app, SIZES[1], "\"Join\"");
        assert_eq!(joins(&app).len(), 1);
    }

    #[test]
    fn a_known_network_is_joined_without_typing_and_forgotten_with_two_taps() {
        let mut app = wifi();
        press(&mut app, SIZES[1], "Demo Phone");
        press(&mut app, SIZES[1], "\"Join\"");
        assert!(matches!(
            joins(&app)[..],
            [WifiCommand::Join {
                password: None,
                hidden: false,
                ..
            }]
        ));
        press(&mut app, SIZES[1], "Forget network");
        assert_eq!(joins(&app).len(), 1);
        app.set_clock(2_000);
        press(&mut app, SIZES[1], "Tap again");
        let forget = WifiCommand::Forget {
            name: "Demo Phone".into(),
        };
        assert_eq!(joins(&app).last(), Some(&&forget));
        assert_eq!(app.wifi.page, WifiPage::List);
    }

    #[test]
    fn a_known_network_out_of_range_cannot_be_joined() {
        for hidden in [false, true] {
            let mut app = wifi();
            let far = app.state.wifi.networks.iter_mut();
            let far = far.into_iter().find(|n| n.bars == 0).expect("one far away");
            far.hidden = hidden;
            let name = far.name.clone();
            press(&mut app, SIZES[1], &name);
            press(&mut app, SIZES[1], "\"Join\"");
            assert_eq!(joins(&app).len(), usize::from(hidden));
        }
    }

    #[test]
    fn the_answer_of_the_daemon_ends_the_joining_each_time() {
        let mut app = wifi();
        press(&mut app, SIZES[1], "Blue Door");
        app.wifi.password = "correct horse".into();
        let answer = WifiState {
            failed: Some(("Blue Door".into(), WifiTrouble::OutOfRange)),
            ..app.state.wifi.clone()
        };
        for n in 1..=2 {
            press(&mut app, SIZES[1], GO);
            assert_eq!(joins(&app).len(), n);
            assert!(app.state.wifi.joining.is_some());
            app.state.wifi = answer.clone();
        }
    }

    #[test]
    fn a_known_network_is_tried_with_the_saved_password_first() {
        for moving in [false, true] {
            let mut app = wifi();
            app.state.gates.keyboard_allowed = !moving;
            app.state.wifi.failed = Some(("Demo Phone".into(), WifiTrouble::WrongPassword));
            press(&mut app, SIZES[1], "Demo Phone");
            press(&mut app, SIZES[1], "New password");
            let typing = app.wifi.page == WifiPage::Password("Demo Phone".into());
            assert_eq!(typing, !moving);
            app.open_wifi_page(WifiPage::Network("Demo Phone".into()));
            press(&mut app, SIZES[1], "\"Join\"");
            assert!(matches!(
                joins(&app)[..],
                [WifiCommand::Join { password: None, .. }]
            ));
        }
    }

    #[test]
    fn a_known_network_with_another_password_takes_it() {
        let mut app = wifi();
        app.state.wifi.failed = Some(("Demo Phone".into(), WifiTrouble::WrongPassword));
        press(&mut app, SIZES[1], "Demo Phone");
        press(&mut app, SIZES[1], "New password");
        assert_eq!(app.wifi.page, WifiPage::Password("Demo Phone".into()));
        app.apply(UiAction::Back);
        assert_eq!(app.wifi.page, WifiPage::Network("Demo Phone".into()));
        app.apply(UiAction::Back);
        assert_eq!(app.wifi.page, WifiPage::List);
        app.apply(UiAction::Back);
        assert_eq!(app.stack.current(), Screen::Home);
    }

    #[test]
    fn the_switch_sends_what_it_shows() {
        for size in SIZES {
            let mut app = wifi();
            press(&mut app, size, "\"Wi-Fi\"");
            assert_eq!(joins(&app), [&WifiCommand::SetOn { on: false }]);
            app.pump(1_000);
            assert!(!app.state.wifi.on);
            press(&mut app, size, "\"Wi-Fi\"");
            assert_eq!(joins(&app)[1..], [&WifiCommand::SetOn { on: true }]);
        }
    }

    #[test]
    fn every_network_has_one_row_and_the_words_that_fit() {
        let state = WifiState {
            available: true,
            on: true,
            joined: Some("Truck".into()),
            failed: Some(("Far".into(), WifiTrouble::OutOfRange)),
            online: Some(false),
            networks: vec![
                network("Truck", 3, WifiLock::Password, true),
                network("Far", 0, WifiLock::Password, true),
                network("Home", 0, WifiLock::Password, true),
                network("Office", 2, WifiLock::Unsupported, false),
            ],
            looked: true,
            ..WifiState::default()
        };
        let mut names = Vec::new();
        for part in parts(&state) {
            match part {
                Part::Top(joined) => names.extend(joined.map(|n| n.name)),
                Part::Networks(all, _) => names.extend(all.iter().map(|n| n.name.clone())),
                Part::Heading(_) => {}
            }
        }
        assert_eq!(names, ["Truck", "Far", "Home", "Office"]);
        let words = |n: usize| below(&state, &state.networks[n]).map(|(words, _)| words);
        let expected = [
            Some(NO_INTERNET),
            Some("Out of range"),
            Some("Not in range"),
            None,
        ];
        assert_eq!([0, 1, 2, 3].map(words), expected);
        // Without the switch there is nothing but it.
        let off = WifiState { on: false, ..state };
        assert!(matches!(parts(&off)[..], [Part::Top(None)]));
    }

    #[test]
    fn every_trouble_has_words_of_its_own() {
        let all = [
            WifiTrouble::WrongPassword,
            WifiTrouble::OutOfRange,
            WifiTrouble::NoAddress,
            WifiTrouble::Unsupported,
            WifiTrouble::Failed,
        ];
        for words in [trouble_words, trouble_help] {
            let mut said: Vec<_> = all.iter().map(|t| words(*t)).collect();
            said.sort_unstable();
            said.dedup();
            assert_eq!(said.len(), all.len());
        }
    }
}
