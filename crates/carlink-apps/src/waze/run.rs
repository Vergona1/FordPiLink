//! One task on Waze's screens: look, do the one next step, see what came of it,
//! and close again what was opened.

use std::sync::Arc;
use std::time::Duration;

use carlink_core::error::{ServiceError, ServiceResult};
use carlink_core::nav::{NavApp, ReportKind, RouteOption, RoutePreferences, RouteProgress};
use tokio::sync::OwnedMutexGuard;
use tokio::time::{Instant, sleep, timeout_at};

use super::labels::{El, Labels};
use super::view::{Place, Row, View};
use super::{Inner, NO_ROUTE, Order, Orders, REPORTING, Shows, StopOutcome, called_off, note};
use crate::app_screen::{Action, Screen};

/// Pause between two looks.
const POLL: Duration = Duration::from_millis(250);

/// How long a screen may take to appear.
const STEP: Duration = Duration::from_secs(3);

/// How long something may take that is perhaps not there at all.
const MAYBE: Duration = Duration::from_millis(1200);

/// How long the search may take.
const SEARCH: Duration = Duration::from_secs(5);

/// How long the second report screen may take to show its kind. It sends itself
/// after a few seconds, so this has to be well below that.
const SHEET: Duration = Duration::from_millis(1500);

/// How long the closing card of a report may take: longer than the countdown.
const SENT: Duration = Duration::from_secs(6);

/// How long Waze may take to come to the front.
const FRONT: Duration = Duration::from_secs(2);

/// Looks in a row that have to show the map before a task counts as done:
/// between two screens it can be there for a moment.
const CALM: u8 = 3;

/// Time for closing one screen: a Back takes up to 1 s to settle, and there is
/// a look on each side of it.
const CLOSING: Duration = Duration::from_millis(2500);

/// Looks at the drive after "New drive" was pressed before it counts as
/// started: "Go now" may still come.
const STARTED: u8 = 12;

/// Tries of one press. A try that is refused has pressed nothing.
const TRIES: usize = 3;

/// Tips that are closed during one task.
const MAX_TIPS: u8 = 2;

/// Pages a list is scrolled on.
const MAX_PAGES: usize = 4;

/// Search results the driver can choose from.
const MAX_CHOICES: usize = 5;

/// How far a report has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Report {
    /// Nothing can go out.
    No,
    /// The second screen may be open, and it sends itself.
    Counting,
}

/// What a press has done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pressed {
    Yes,
    /// The answer was lost, or the screen changed at that moment.
    Perhaps,
}

/// How the second report screen ended.
enum Sheet {
    Open,
    Thanks,
    Gone,
}

pub(super) struct Run {
    inner: Arc<Inner>,
    /// Orders given after this one count.
    since: Orders,
    /// It closes what was opened, or has not begun yet.
    closing: bool,
    labels: Arc<Labels>,
    view: View,
    until: Instant,
    /// Screens this task has opened, at most.
    opened: u8,
    tips: u8,
    report: Report,
    /// A card like the one after a report was there before.
    old_card: bool,
    /// What the map itself has.
    map_extras: Extras,
    _busy: OwnedMutexGuard<()>,
}

impl Run {
    /// Looks at Waze for the first time.
    pub async fn begin(
        inner: Arc<Inner>,
        since: Orders,
        busy: OwnedMutexGuard<()>,
        limit: Duration,
    ) -> ServiceResult<Self> {
        if !inner.screen.is_ready() {
            return Err(ServiceError::unavailable(
                "the link to Android is not up yet, so Waze cannot be operated",
            ));
        }
        let file = inner.options.labels.clone();
        let labels = tokio::task::spawn_blocking(move || Labels::load(file.as_deref())).await;
        let labels = Arc::new(labels.unwrap_or_default());
        let mut run = Self {
            inner,
            since,
            closing: true,
            view: View::new(Screen::default(), labels.clone()),
            labels,
            until: Instant::now() + limit,
            opened: 0,
            tips: 0,
            report: Report::No,
            old_card: false,
            map_extras: Extras::default(),
            _busy: busy,
        };
        let front = Instant::now() + FRONT;
        loop {
            match run.look().await {
                Ok(()) => {
                    run.closing = false;
                    return Ok(run);
                }
                Err(ServiceError::NotFound(_)) if Instant::now() >= front => {
                    return Err(ServiceError::unavailable("Waze is not on the screen"));
                }
                Err(ServiceError::NotFound(_)) => sleep(POLL).await,
                Err(e) => return Err(e),
            }
        }
    }

    async fn look(&mut self) -> ServiceResult<()> {
        let looking = self.inner.screen.look(NavApp::Waze);
        let screen = self.unless_called_off(looking).await?;
        self.view = View::new(screen, self.labels.clone());
        Ok(())
    }

    /// Does one thing and takes the screen it leads to.
    async fn act(&mut self, action: Action) -> ServiceResult<()> {
        let acting = self
            .inner
            .screen
            .act(NavApp::Waze, self.view.look(), action);
        let screen = self.unless_called_off(acting).await?;
        self.view = View::new(screen, self.labels.clone());
        Ok(())
    }

    /// The strongest order that does not concern this task now.
    fn deaf_to(&self) -> Order {
        match (self.report, self.closing) {
            (Report::Counting, _) => Order::Leave,
            (Report::No, true) => Order::Close,
            (Report::No, false) => Order::Go,
        }
    }

    fn is_called_off(&self) -> bool {
        self.inner.orders.borrow().since(self.since) > self.deaf_to()
    }

    async fn unless_called_off<T>(
        &self,
        work: impl Future<Output = ServiceResult<T>> + Send,
    ) -> ServiceResult<T> {
        let mut orders = self.inner.orders.subscribe();
        let (since, deaf_to) = (self.since, self.deaf_to());
        tokio::select! {
            biased;
            _ = orders.wait_for(|now| now.since(since) > deaf_to) => Err(called_off()),
            done = timeout_at(self.until, work) => {
                done.unwrap_or_else(|_| Err(out_of_time()))
            }
        }
    }

    async fn press_node(&mut self, node: usize) -> ServiceResult<()> {
        let node = self.view.nodes()[node].id;
        self.act(Action::Press { node }).await
    }

    /// Waits for something that has to come; see [`Run::wait_for`].
    async fn wait<T>(
        &mut self,
        step: &'static str,
        limit: Duration,
        test: impl FnMut(&View) -> ServiceResult<Option<T>> + Send,
    ) -> ServiceResult<T> {
        let found = self.wait_for(step, limit, test).await;
        if found.is_err() && !self.is_called_off() {
            self.note(step).await;
        }
        found
    }

    /// Waits until `test` finds what it looks for. Harmless tips in front are
    /// closed meanwhile.
    async fn wait_for<T>(
        &mut self,
        step: &'static str,
        limit: Duration,
        mut test: impl FnMut(&View) -> ServiceResult<Option<T>> + Send,
    ) -> ServiceResult<T> {
        let end = self.until.min(Instant::now() + limit);
        let mut fresh = true;
        let mut problem = None;
        loop {
            if fresh {
                problem = match test(&self.view) {
                    Ok(Some(found)) => return Ok(found),
                    Ok(None) => None,
                    Err(e) => Some(e),
                };
                if self.close_tip().await {
                    continue;
                }
            }
            if self.is_called_off() {
                return Err(called_off());
            }
            if Instant::now() >= end {
                break;
            }
            sleep(POLL).await;
            fresh = match self.look().await {
                Ok(()) => true,
                Err(e) => {
                    problem = Some(e);
                    false
                }
            };
        }
        Err(match problem {
            Some(ServiceError::NotFound(_)) => {
                ServiceError::unavailable("Waze is not on the screen any more")
            }
            Some(e) => e,
            None if Instant::now() >= self.until => out_of_time(),
            None => stuck(step),
        })
    }

    async fn close_tip(&mut self) -> bool {
        if self.report != Report::No || self.tips >= MAX_TIPS {
            return false;
        }
        let Some(tip) = self.view.tip() else {
            return false;
        };
        self.tips += 1;
        self.press_node(tip).await.is_ok()
    }

    /// Writes down what an unknown screen is made of, when that is wanted.
    async fn note(&self, step: &'static str) {
        let place = self.view.place().name();
        tracing::info!(
            step,
            place,
            nodes = self.view.nodes().len(),
            "Waze shows something else"
        );
        if let Some(path) = self.inner.options.diagnostic.clone() {
            let text = note::describe(step, &self.view);
            let write = move || carlink_core::fsutil::write_atomic_private(&path, text.as_bytes());
            match tokio::task::spawn_blocking(write).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!(error = %e, "the Waze diagnostic was not written"),
                Err(_) => tracing::warn!("the Waze diagnostic was not written"),
            }
        }
    }

    /// Presses an element of the screen that is shown now. A refused press is
    /// repeated only on the same screen, with the element found anew.
    async fn press(&mut self, step: &'static str, el: El) -> ServiceResult<()> {
        self.press_found(step, |v| v.find(el)).await
    }

    async fn press_found(
        &mut self,
        step: &'static str,
        find: impl Fn(&View) -> ServiceResult<Option<usize>> + Send + Sync,
    ) -> ServiceResult<()> {
        let place = self.view.place();
        for _ in 0..TRIES {
            let node = self.wait(step, STEP, &find).await?;
            match self.press_node(node).await {
                Ok(()) => return Ok(()),
                // Refused, or pressed while Waze changed windows. The next
                // screen tells.
                Err(ServiceError::NotFound(_)) => {
                    sleep(POLL).await;
                    if self.look().await.is_ok() && self.view.place() != place {
                        return Ok(());
                    }
                }
                // Perhaps pressed: the next step sees what came of it.
                Err(ServiceError::Timeout(_)) if Instant::now() < self.until => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        self.note(step).await;
        Err(stuck(step))
    }

    /// Like [`Run::press`], for a button that opens a screen.
    async fn open(&mut self, step: &'static str, el: El) -> ServiceResult<()> {
        self.opened += 1;
        self.press(step, el).await
    }

    /// Goes to the map from the screens that Back leaves without a loss.
    async fn reach_map(&mut self) -> ServiceResult<()> {
        for _ in 0..=TRIES {
            let place = self
                .wait("map", MAYBE, |v| {
                    Ok(Some(v.place()).filter(|p| *p != Place::Unknown))
                })
                .await?;
            match place {
                Place::Map => {
                    self.map_extras = extras(&self.view);
                    return Ok(());
                }
                Place::ReportMenu | Place::TripPanel | Place::Settings => {
                    match self.act(Action::Back).await {
                        Ok(()) | Err(ServiceError::NotFound(_)) => {}
                        Err(e) => return Err(e),
                    }
                    sleep(POLL).await;
                    self.look().await?;
                }
                _ => break,
            }
        }
        Err(ServiceError::unavailable(
            "Waze does not show its map; something else is open in it",
        ))
    }

    async fn need_route(&mut self) -> ServiceResult<()> {
        self.reach_map().await?;
        // The trip bar can be away for a moment.
        let driving = |v: &View| Ok(v.driving().then_some(()));
        let found = self.wait("route", MAYBE, driving).await;
        found.map_err(|e| match e {
            ServiceError::Backend(_) => no_route(),
            e => e,
        })
    }

    async fn open_trip_panel(&mut self) -> ServiceResult<()> {
        self.opened += 1;
        self.press_found("trip_bar", View::find_trip_bar).await?;
        let is_panel = |v: &View| Ok((v.place() == Place::TripPanel).then_some(()));
        self.wait("trip_panel", STEP, is_panel).await
    }

    fn on_map(&self) -> bool {
        is_map(&self.view, self.map_extras)
    }

    /// Closes what this task has opened: Back until the map is there, never
    /// more often than screens were opened. After [`Order::Leave`] nothing is
    /// closed but the second screen of a report.
    pub async fn finish(&mut self) {
        self.closing = true;
        if self.opened == 0 || self.is_called_off() {
            return;
        }
        let leaves = self.inner.orders.borrow().since(self.since) >= Order::Leave;
        let screens = if leaves { 1 } else { self.opened };
        self.until = Instant::now() + CLOSING * u32::from(screens);
        // A report sheet can come late over a map that is there already.
        let sending = self.report == Report::Counting;
        let enough = if sending { CALM } else { 1 };
        let mut seen = self.look().await.is_ok();
        // Between two screens there can be something else for a moment.
        let mut patience = 2;
        while self.opened > 0 {
            let mut calm = 0;
            loop {
                // The closing card of a report goes by itself.
                let card = self.view.place() == Place::Unknown && self.view.has(El::ReportThanks);
                if seen && (self.on_map() || card) {
                    calm += 1;
                    if calm >= enough {
                        return;
                    }
                } else if patience == 0 {
                    break;
                } else {
                    calm = 0;
                    patience -= 1;
                }
                if self.is_called_off() || Instant::now() >= self.until {
                    return;
                }
                sleep(POLL).await;
                seen = self.look().await.is_ok();
            }
            if !seen {
                return;
            }
            self.opened -= 1;
            let cancel = self.view.find(El::CancelReport).ok().flatten();
            let left = match cancel.filter(|_| self.view.place() == Place::ReportSheet) {
                Some(node) => self.press_node(node).await,
                None => self.act(Action::Back).await,
            };
            if let Err(e) = &left {
                tracing::debug!(kind = e.kind(), "a screen of Waze was not closed");
            }
            // The answer to a press is a look at the settled screen already.
            seen = left.is_ok();
            patience = 1;
        }
    }

    // ---- reports ----

    /// The press that opens the second screen comes before `latest` or not at
    /// all.
    pub async fn report(&mut self, kind: ReportKind, latest: Instant) -> ServiceResult<()> {
        self.inner.check_report_pause()?;
        let kind = El::kind(kind);
        self.open_report_menu(kind).await?;
        if Instant::now() >= latest {
            return Err(out_of_time());
        }
        if self.is_called_off() {
            return Err(called_off());
        }

        // From here on a report can go out by itself.
        self.inner.set_reported(Some(Instant::now()));
        self.report = Report::Counting;
        self.until = Instant::now() + REPORTING;
        self.opened += 1;
        if let Err(e) = self.press_kind(kind).await {
            self.report = Report::No;
            self.inner.set_reported(None);
            return Err(e);
        }
        match self.wait_for_sheet(kind).await {
            Ok(Sheet::Open) => {}
            Ok(Sheet::Thanks) => return self.sent(),
            Ok(Sheet::Gone) => return Err(unsure()),
            Err(_) => return Err(self.call_off().await),
        }
        self.send(kind).await
    }

    /// Opens the menu and finds the tile of `kind` in it.
    async fn open_report_menu(&mut self, kind: El) -> ServiceResult<()> {
        self.reach_map().await?;
        self.old_card = self.view.has(El::ReportThanks);
        self.open("report_button", El::MapReport).await?;
        let is_menu = |v: &View| Ok((v.place() == Place::ReportMenu).then_some(()));
        self.wait("report_menu", STEP, is_menu).await?;
        let tile = |v: &View| v.find(kind);
        if self.wait_for("report_kind", MAYBE, tile).await.is_err() {
            // Some tiles are below the edge.
            if let Some(list) = self.view.list() {
                let node = self.view.nodes()[list].id;
                self.act(Action::Scroll { node }).await?;
            }
            let found = self.wait("report_kind", MAYBE, tile).await;
            found.map_err(|e| match e {
                ServiceError::Backend(_) if !self.view.has(kind) => ServiceError::NotFound(
                    "Waze does not offer this kind of report here; nothing was reported".into(),
                ),
                e => e,
            })?;
        }
        Ok(())
    }

    /// An error means that no report was opened.
    async fn press_kind(&mut self, kind: El) -> ServiceResult<()> {
        for _ in 0..TRIES {
            let tile = self.view.find(kind)?;
            let Some(tile) = tile.filter(|_| self.view.place() == Place::ReportMenu) else {
                break;
            };
            match self.press_node(tile).await {
                Err(ServiceError::NotFound(_)) => {
                    // Refused; or pressed, and then the menu goes away.
                    sleep(POLL * 2).await;
                    if self.look().await.is_err() || self.view.place() != Place::ReportMenu {
                        return Ok(());
                    }
                }
                Err(ServiceError::InvalidArgument(_)) => break,
                // An answer that is missing does not mean that nothing happened.
                _ => return Ok(()),
            }
        }
        self.note("report_kind").await;
        Err(ServiceError::Backend(
            "the report menu of Waze did not take the press; nothing was reported".into(),
        ))
    }

    async fn wait_for_sheet(&mut self, kind: El) -> ServiceResult<Sheet> {
        let (old_card, extras) = (self.old_card, self.map_extras);
        let mut calm = 0;
        // The map can be there for a moment before the sheet comes, and behind
        // a sheet that is not recognised.
        let test = move |v: &View| {
            calm = if is_map(v, extras) { calm + 1 } else { 0 };
            Ok(if v.is_sheet_of(kind) {
                Some(Sheet::Open)
            } else if thanked(v, old_card) {
                Some(Sheet::Thanks)
            } else if calm >= CALM {
                Some(Sheet::Gone)
            } else {
                None
            })
        };
        self.wait("report_sheet", SHEET, test).await
    }

    /// Presses "Report" on the sheet of `kind` and sees whether it went out.
    async fn send(&mut self, kind: El) -> ServiceResult<()> {
        let mut pressed = None;
        for _ in 0..TRIES {
            let button = match self.view.find(El::SendReport) {
                Ok(Some(button)) if self.view.is_sheet_of(kind) => button,
                _ => {
                    self.note("send_report").await;
                    return Err(self.call_off().await);
                }
            };
            match self.press_node(button).await {
                Ok(()) => pressed = Some(Pressed::Yes),
                Err(ServiceError::NotFound(_)) => {
                    // A press that went through closes the sheet. When it still
                    // stands there a second later, this one did not.
                    sleep(Duration::from_secs(1)).await;
                    if self.look().await.is_ok() && self.view.is_sheet_of(kind) {
                        continue;
                    }
                    pressed = Some(Pressed::Perhaps);
                }
                Err(_) => pressed = Some(Pressed::Perhaps),
            }
            break;
        }
        self.see_it_out(pressed.unwrap_or(Pressed::Perhaps)).await
    }

    /// Nothing is pressed here any more: a second press could send twice.
    async fn see_it_out(&mut self, pressed: Pressed) -> ServiceResult<()> {
        let end = self.until.min(Instant::now() + SENT);
        let mut gone = 0;
        let mut fresh = pressed == Pressed::Yes;
        loop {
            if fresh {
                if thanked(&self.view, self.old_card) {
                    return self.sent();
                }
                if !self.on_map() {
                    gone = 0;
                } else {
                    gone += 1;
                    if pressed == Pressed::Yes {
                        return self.sent();
                    }
                    // The card may come after the sheet has gone.
                    if gone > 6 {
                        return Err(unsure());
                    }
                }
            }
            if Instant::now() >= end {
                break;
            }
            sleep(POLL).await;
            fresh = self.look().await.is_ok();
        }
        self.note("report_sent").await;
        // `finish` cancels a sheet that still stands there.
        Err(unsure())
    }

    fn sent(&mut self) -> ServiceResult<()> {
        self.report = Report::No;
        self.inner.set_reported(Some(Instant::now()));
        Ok(())
    }

    /// Closes the second screen before it sends itself. The error says whether
    /// that worked.
    async fn call_off(&mut self) -> ServiceError {
        let mut closed = false;
        for _ in 0..TRIES {
            if self.look().await.is_err() || thanked(&self.view, self.old_card) {
                break;
            }
            // Cancel is only sure where it stands beside "Report".
            let cancel = self.view.find(El::CancelReport).ok().flatten();
            let done = match cancel {
                _ if self.on_map() => break,
                Some(node) => self.press_node(node).await,
                None => self.act(Action::Back).await,
            };
            match done {
                Ok(()) => {
                    closed = true;
                    break;
                }
                // Refused: look again and try again.
                Err(ServiceError::NotFound(_)) => {}
                Err(_) => break,
            }
        }
        if closed {
            let end = Instant::now() + MAYBE;
            loop {
                if thanked(&self.view, self.old_card) {
                    break;
                }
                if self.on_map() || self.view.place() == Place::ReportMenu {
                    self.report = Report::No;
                    self.inner.set_reported(None);
                    return ServiceError::Backend(
                        "Waze showed another report screen than expected; nothing was reported"
                            .into(),
                    );
                }
                if Instant::now() >= end {
                    break;
                }
                sleep(POLL).await;
                if self.look().await.is_err() {
                    break;
                }
            }
        }
        unsure()
    }

    // ---- stops ----

    /// Searches for the stop in Waze itself.
    pub async fn add_stop(
        &mut self,
        name: &str,
        address: Option<&str>,
    ) -> ServiceResult<StopOutcome> {
        self.need_route().await?;
        self.open_trip_panel().await?;
        if self.view.has(El::RemoveStop) {
            return Err(has_stop());
        }
        self.open("add_stop", El::AddStop).await?;
        let field = |v: &View| Ok(v.search_field().filter(|_| v.place() != Place::TripPanel));
        let mut typed = false;
        for _ in 0..TRIES {
            let node = self.wait("search_field", STEP, field).await?;
            let node = self.view.nodes()[node].id;
            let text = name.to_owned();
            // The keyboard takes a Back of its own.
            self.opened += 1;
            match self.act(Action::SetText { node, text }).await {
                Ok(()) => typed = true,
                Err(ServiceError::NotFound(_)) => {
                    sleep(POLL).await;
                    self.look().await?;
                    continue;
                }
                Err(e) => return Err(e),
            }
            break;
        }
        if !typed {
            return Err(stuck("search_field"));
        }
        let rows = self.settled_results().await?;
        let Some(row) = choose(&rows, name, address) else {
            // Name and address; the driver is asked about nothing else.
            let told = |r: &Row<Vec<String>>| r.what[..r.what.len().min(2)].join(", ");
            let choices = rows.iter().take(MAX_CHOICES).map(told);
            return Ok(StopOutcome::Choices(choices.collect()));
        };
        let wanted = rows[row].what.clone();
        self.opened += 1;
        // The list may have moved on; only the same entry is pressed.
        self.press_found("search_result", |v| {
            let same = v.results().into_iter().filter(|r| r.what == wanted);
            let same: Vec<usize> = same.map(|r| r.node).collect();
            match same[..] {
                [] => Ok(None),
                [one] => Ok(Some(one)),
                _ => Err(ServiceError::Backend("Waze shows this place twice".into())),
            }
        })
        .await?;
        self.go_to_stop().await?;
        Ok(StopOutcome::Added)
    }

    /// The results once two looks in a row show the same ones; none when that
    /// does not happen.
    async fn settled_results(&mut self) -> ServiceResult<Vec<Row<Vec<String>>>> {
        let mut before: Vec<Vec<String>> = Vec::new();
        let settled = |v: &View| {
            let rows = v.results();
            let now: Vec<Vec<String>> = rows.iter().map(|r| r.what.clone()).collect();
            let same = !now.is_empty() && now == before;
            before = now;
            Ok(same.then_some(rows))
        };
        match self.wait("search_results", SEARCH, settled).await {
            Err(ServiceError::Backend(_)) => Ok(Vec::new()),
            other => other,
        }
    }

    /// Makes the place whose page a link has just opened the stop.
    pub async fn add_opened_stop(&mut self) -> ServiceResult<()> {
        // The page is this task's to close.
        self.opened += 1;
        self.go_to_stop().await
    }

    /// From the page of a place to "Add a stop". "Go now" without that choice
    /// before it would replace the destination and is not pressed.
    async fn go_to_stop(&mut self) -> ServiceResult<()> {
        let next = |v: &View| {
            Ok(match v.place() {
                Place::Destination | Place::DriveOrStop if v.has(El::AddStop) => Some(El::AddStop),
                Place::Destination => Some(El::Go),
                Place::DriveOrStop => return Err(has_stop()),
                _ => None,
            })
        };
        let mut step = self.wait("place_page", SEARCH, next).await?;
        if step == El::Go {
            self.open("go", El::Go).await?;
            step = self
                .wait("add_or_new", STEP, |v| {
                    Ok(next(v)?.filter(|el| *el == El::AddStop))
                })
                .await?;
        }
        self.open("add_stop", step).await?;
        self.start_or_map("stop_added").await
    }

    /// Presses "Go now" when Waze asks for it, and waits for the map.
    async fn start_or_map(&mut self, step: &'static str) -> ServiceResult<()> {
        let extras = self.map_extras;
        let mut calm = 0;
        let next = |v: &View| {
            if v.has(El::GoNow) {
                calm = 0;
                return Ok(v.find(El::GoNow)?.map(|_| true));
            }
            let done = is_map(v, extras) && v.driving();
            calm = if done { calm + 1 } else { 0 };
            Ok((calm >= CALM).then_some(false))
        };
        if self.wait(step, SEARCH, next).await? {
            self.press("go_now", El::GoNow).await?;
            let on_way = |v: &View| {
                let done = v.place() == Place::Map && v.driving();
                Ok(done.then_some(()))
            };
            self.wait(step, SEARCH, on_way).await?;
        }
        self.opened = 0;
        Ok(())
    }

    pub async fn remove_stops(&mut self) -> ServiceResult<()> {
        self.need_route().await?;
        self.open_trip_panel().await?;
        if !self.view.has(El::RemoveStop) {
            if !self.view.has(El::StopRow) {
                return Err(ServiceError::NotFound(
                    "Waze shows no stop on the route".into(),
                ));
            }
            self.open("stop_row", El::StopRow).await?;
        }
        self.press("remove_stop", El::RemoveStop).await?;
        let gone = |v: &View| {
            let known = matches!(v.place(), Place::TripPanel | Place::Map | Place::Routes);
            Ok((known && !v.has(El::RemoveStop)).then_some(()))
        };
        self.wait("stop_removed", STEP, gone).await?;
        if self.view.has(El::GoNow) {
            return self.start_or_map("stop_removed").await;
        }
        Ok(())
    }

    // ---- routes ----

    async fn open_routes(&mut self) -> ServiceResult<Vec<Row<RouteOption>>> {
        let rows = |v: &View| {
            let rows = v.routes();
            let shown = v.place() == Place::Routes && !rows.is_empty();
            Ok(shown.then_some(rows))
        };
        if self.view.place() != Place::Routes {
            self.need_route().await?;
            if !self.view.has(El::AlternateRoutes) {
                self.open_trip_panel().await?;
            }
            self.open("alternate_routes", El::AlternateRoutes).await?;
            // The only other route is a list of one entry.
            let map_rows = self.map_extras.rows;
            let listed = |v: &View| {
                let rows = v.routes();
                let other = v.place() != Place::TripPanel && rows.len() > map_rows;
                Ok(other.then_some(rows))
            };
            return self.wait("route_list", SEARCH, listed).await;
        }
        self.wait("route_list", SEARCH, rows).await
    }

    pub async fn route_options(&mut self) -> ServiceResult<Vec<RouteOption>> {
        let rows = self.open_routes().await?;
        let routes: Vec<RouteOption> = rows.into_iter().map(|r| r.what).collect();
        self.inner.remember_routes(&routes);
        Ok(routes)
    }

    pub async fn choose_route(&mut self, number: u8) -> ServiceResult<RouteOption> {
        let rows = self.open_routes().await?;
        // The driver means the list he was told, which can have a new order.
        let told = self.inner.told_routes();
        let place = usize::from(number).checked_sub(1);
        let wanted = match &told {
            Some(told) => place.and_then(|i| told.get(i)).cloned(),
            None => place.and_then(|i| rows.get(i)).map(|r| r.what.clone()),
        };
        let wanted = wanted.ok_or_else(|| {
            ServiceError::NotFound("Waze offers no route with this number".into())
        })?;
        let is_wanted = move |r: &RouteOption| match (&wanted.via, &r.via) {
            (None, None) => wanted.distance == r.distance && wanted.number == r.number,
            (a, b) => a == b,
        };
        let find = |v: &View| {
            let rows = v.routes();
            let same: Vec<&Row<RouteOption>> = rows.iter().filter(|r| is_wanted(&r.what)).collect();
            // Two routes over the same road: the number has to agree as well.
            Ok(match same[..] {
                [one] => Some((one.node, one.what.clone())),
                _ => same
                    .iter()
                    .find(|r| r.what.number == number)
                    .map(|r| (r.node, r.what.clone())),
            })
        };
        let Some((_, mut route)) = find(&self.view)? else {
            self.inner.remember_routes(&[]);
            return Err(ServiceError::NotFound(
                "the routes have changed since; list them again".into(),
            ));
        };
        self.press_found("route", |v| Ok(find(v)?.map(|(node, _)| node)))
            .await?;
        self.inner.remember_routes(&[]);
        self.start_chosen().await?;
        route.active = true;
        Ok(route)
    }

    /// The button that takes a route is not known for sure: "Go now" or "Go",
    /// or none and the map is back.
    async fn start_chosen(&mut self) -> ServiceResult<()> {
        let extras = self.map_extras;
        let back = move |v: &View| is_map(v, extras) && v.driving();
        let mut calm = 0;
        let next = |v: &View| {
            for el in [El::GoNow, El::Go] {
                if v.has(el) {
                    return Ok(v.find(el)?.map(|_| Some(el)));
                }
            }
            calm = if back(v) { calm + 1 } else { 0 };
            Ok((calm >= CALM).then_some(None))
        };
        if let Some(button) = self.wait("route_chosen", STEP, next).await? {
            self.press("route_chosen", button).await?;
            let done = |v: &View| Ok(back(v).then_some(()));
            self.wait("route_chosen", SEARCH, done).await?;
        }
        self.opened = 0;
        Ok(())
    }

    /// After a link with a new destination: answers "New drive" and presses
    /// "Go now" when Waze waits for that. The old route stays on the map until
    /// Waze has worked out the new one, so a map with a route proves nothing.
    pub async fn start_opened_drive(
        &mut self,
        mut before: Option<RouteProgress>,
    ) -> ServiceResult<()> {
        let step = "drive_started";
        let mut pressed: Vec<El> = Vec::new();
        let (mut quiet, mut changed) = (0, 0);
        loop {
            let place = self.view.place();
            let button = match place {
                Place::DriveOrStop => Some(El::NewDrive),
                Place::Routes if self.view.has(El::GoNow) => Some(El::GoNow),
                Place::Destination if self.view.has(El::Go) => Some(El::Go),
                _ => None,
            };
            if let Some(el) = button {
                (quiet, changed) = (0, 0);
                if !pressed.contains(&el) && matches!(self.view.find(el), Ok(Some(_))) {
                    self.press(step, el).await?;
                    pressed.push(el);
                    continue;
                }
            } else if place == Place::Map
                && let Some(now) = self.view.progress()
            {
                quiet += 1;
                let old = before.get_or_insert_with(|| now.clone());
                changed = if other_drive(old, &now) {
                    changed + 1
                } else {
                    0
                };
                let started = match pressed.last() {
                    None => false,
                    Some(El::NewDrive) => quiet >= STARTED,
                    Some(_) => quiet >= CALM,
                };
                if started || changed >= 2 {
                    return Ok(());
                }
            }
            if self.close_tip().await {
                continue;
            }
            if self.is_called_off() {
                return Err(called_off());
            }
            if Instant::now() + POLL >= self.until {
                break;
            }
            sleep(POLL).await;
            match self.look().await {
                Ok(()) | Err(ServiceError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        if !pressed.is_empty() && quiet > 0 {
            return Ok(());
        }
        self.note(step).await;
        Err(stuck(step))
    }

    // ---- settings ----

    pub async fn set_route_preferences(&mut self, roads: RoutePreferences) -> ServiceResult<()> {
        let open = [
            (El::AvoidTolls, roads.avoid_tolls),
            (El::AvoidHighways, roads.avoid_highways),
            (El::AvoidFerries, roads.avoid_ferries),
        ]
        .into_iter()
        .filter_map(|(el, on)| Some((el, on?)))
        .collect();
        self.reach_map().await?;
        self.set_switches("navigation_settings", El::NavigationSettings, open)
            .await
    }

    /// Brings the map back to the car if it was moved away.
    pub async fn recenter(&mut self) -> ServiceResult<bool> {
        self.reach_map().await?;
        if !matches!(self.view.find(El::Recenter), Ok(Some(_))) {
            return Ok(false);
        }
        self.press("recenter", El::Recenter).await?;
        let back = |v: &View| Ok((!v.has(El::Recenter)).then_some(()));
        self.wait("recenter", STEP, back).await?;
        Ok(true)
    }

    /// Lets the map turn with the car again. North at the top is a setting that Waze
    /// keeps; a tap on its compass sets it too. The compass itself is not pressed: it
    /// turns the setting over, whatever it is.
    pub async fn north_up_off(&mut self) -> ServiceResult<()> {
        self.reach_map().await?;
        let off = vec![(El::NorthUp, false)];
        self.set_switches("map_display", El::MapDisplay, off).await
    }

    /// Opens a page of the settings from the map and puts these switches in the wanted
    /// positions.
    async fn set_switches(
        &mut self,
        step: &'static str,
        page: El,
        mut open: Vec<(El, bool)>,
    ) -> ServiceResult<()> {
        self.open("main_menu", El::MainMenu).await?;
        self.scroll_to("settings", El::Settings).await?;
        self.open("settings", El::Settings).await?;
        self.scroll_to(step, page).await?;
        self.open(step, page).await?;
        let shown = |v: &View| Ok(El::SWITCHES.iter().any(|el| v.has(*el)).then_some(()));
        for page in 0..=MAX_PAGES {
            let limit = if page == 0 { STEP } else { MAYBE };
            // The rows may be further down.
            let _ = self.wait_for("switches", limit, shown).await;
            let here: Vec<(El, bool)> = open
                .iter()
                .copied()
                .filter(|o| self.view.has(o.0))
                .collect();
            for (el, on) in here {
                self.set_switch(el, on).await?;
                open.retain(|o| o.0 != el);
            }
            if open.is_empty() {
                return Ok(());
            }
            if !self.scroll().await? {
                break;
            }
        }
        self.note("switches").await;
        Err(ServiceError::Backend(
            "not all of these settings were found in Waze; the ones that were are set".into(),
        ))
    }

    /// One page on. `false` at the end.
    async fn scroll(&mut self) -> ServiceResult<bool> {
        let Some(list) = self.view.list() else {
            return Ok(false);
        };
        let node = self.view.nodes()[list].id;
        let before = self.view.texts().to_vec();
        match self.act(Action::Scroll { node }).await {
            Ok(()) => Ok(self.view.texts() != before),
            Err(ServiceError::NotFound(_)) => {
                self.look().await?;
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    async fn scroll_to(&mut self, step: &'static str, el: El) -> ServiceResult<()> {
        for _ in 0..MAX_PAGES {
            let found = self.wait_for(step, MAYBE, |v| v.find(el)).await;
            match found {
                Ok(_) => return Ok(()),
                Err(e) => {
                    if self.view.has(el) || !self.scroll().await? {
                        self.note(step).await;
                        return Err(e);
                    }
                }
            }
        }
        self.note(step).await;
        Err(stuck(step))
    }

    /// Presses a switch only when it is known to be in the other position.
    async fn set_switch(&mut self, el: El, on: bool) -> ServiceResult<()> {
        for _ in 0..TRIES {
            let Some(switch) = self.view.switch(el)? else {
                self.note("switch").await;
                return Err(ServiceError::Backend(
                    "Waze does not say whether this setting is on, so it was not touched".into(),
                ));
            };
            if switch.on == on {
                return Ok(());
            }
            match self.press_node(switch.node).await {
                Ok(()) | Err(ServiceError::Timeout(_)) => {
                    let is_set = |v: &View| Ok(v.switch(el)?.filter(|s| s.on == on).map(|_| ()));
                    return self.wait("switch", STEP, is_set).await;
                }
                // Read it again before another press.
                Err(ServiceError::NotFound(_)) => {
                    sleep(POLL).await;
                    self.look().await?;
                }
                Err(e) => return Err(e),
            }
        }
        Err(stuck("switch"))
    }

    // ---- guidance ----

    pub async fn glance(&mut self) -> ServiceResult<Option<RouteProgress>> {
        Ok(self.view.progress())
    }

    pub async fn shows(&mut self) -> ServiceResult<Shows> {
        Ok(if self.view.driving() {
            Shows::Drive
        } else if self.view.place() == Place::Map {
            Shows::Map
        } else {
            Shows::Other
        })
    }

    /// Reads only; presses nothing.
    pub async fn progress(&mut self) -> ServiceResult<RouteProgress> {
        for _ in 0..3 {
            if let Some(progress) = self.view.progress() {
                return Ok(progress);
            }
            sleep(POLL).await;
            self.look().await?;
        }
        if self.view.place() == Place::Map {
            return Err(no_route());
        }
        self.note("progress").await;
        Err(ServiceError::unavailable(
            "Waze does not show the drive now",
        ))
    }

    pub async fn stop_guidance(&mut self) -> ServiceResult<()> {
        self.need_route().await?;
        self.open_trip_panel().await?;
        self.press("stop", El::StopGuidance).await?;
        let stopped = |v: &View| Ok((v.place() == Place::Map && !v.driving()).then_some(()));
        self.wait("stopped", STEP, stopped).await
    }
}

/// The card after a report is there. While the second screen is still open,
/// or when a card was there before, it does not mean this report.
fn thanked(view: &View, old_card: bool) -> bool {
    !old_card && view.has(El::ReportThanks) && view.place() != Place::ReportSheet
}

/// What can lie over the map while the map is still in the tree.
#[derive(Debug, Clone, Copy, Default)]
struct Extras {
    /// Entries that look like a route.
    rows: usize,
    /// Text fields.
    fields: usize,
    /// Signs of the second report screen: its button and its choices.
    sheet: usize,
}

fn extras(view: &View) -> Extras {
    let details = El::KINDS.iter().filter_map(|k| k.detail());
    let signs = details.chain([El::SendReport]);
    Extras {
        rows: view.routes().len(),
        fields: view.nodes().iter().filter(|n| n.editable).count(),
        sheet: signs.map(|el| view.hits(el).len()).sum(),
    }
}

/// The map with no more on it than at the start of the task.
fn is_map(view: &View, map: Extras) -> bool {
    let now = extras(view);
    view.place() == Place::Map
        && now.rows <= map.rows
        && now.fields <= map.fields
        && now.sheet <= map.sheet
}

/// Not the same drive some seconds later: that one is hardly any shorter, and
/// traffic moves its arrival by a minute or two.
fn other_drive(before: &RouteProgress, now: &RouteProgress) -> bool {
    let minutes = match (before.minutes_left, now.minutes_left) {
        (Some(a), Some(b)) => a.abs_diff(b) >= 3,
        _ => false,
    };
    let distance = match (far(before), far(now)) {
        (Some((a, unit)), Some((b, other))) => unit == other && (a - b).abs() > 1.0,
        _ => false,
    };
    minutes || distance
}

/// The distance left when it is miles or kilometres. Below that a drive is
/// told by its time.
fn far(drive: &RouteProgress) -> Option<(f64, String)> {
    let text = drive.distance_left.as_deref()?.trim().replace(',', "");
    let unit = text.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    let number = text[..text.len() - unit.len()].parse().ok()?;
    let unit = unit.trim().to_lowercase();
    ["mi", "km"]
        .contains(&unit.as_str())
        .then_some((number, unit))
}

/// The one result that is clearly the place asked for.
fn choose(rows: &[Row<Vec<String>>], name: &str, address: Option<&str>) -> Option<usize> {
    let name = words(name);
    let address = address.map(words).filter(|a| !a.is_empty());
    let has_all = |row: &[String], wanted: &[String]| {
        let row = words(&row.join(" "));
        wanted.iter().all(|w| row.contains(w))
    };
    let matching = |test: &dyn Fn(&[String]) -> bool| -> Vec<usize> {
        let rows = rows.iter().enumerate();
        rows.filter(|(_, r)| test(&r.what))
            .map(|(i, _)| i)
            .collect()
    };
    if name.is_empty() {
        return None;
    }
    if let Some(address) = &address {
        // House number and street; town and state are written in many ways.
        let street = &address[..address.len().min(3)];
        let there = matching(&|r| has_all(r, street) && has_all(r, &name));
        return match there[..] {
            [one] => Some(one),
            _ => None,
        };
    }
    let exact = matching(&|r| r.first().is_some_and(|first| words(first) == name));
    let found = if exact.is_empty() {
        matching(&|r| has_all(r, &name))
    } else {
        exact
    };
    match found[..] {
        [one] => Some(one),
        _ => None,
    }
}

fn words(text: &str) -> Vec<String> {
    let text = text.to_lowercase().replace(['\'', '\u{2019}'], "");
    let words = text.split(|c: char| !c.is_alphanumeric());
    words.filter(|w| !w.is_empty()).map(str::to_owned).collect()
}

fn stuck(step: &str) -> ServiceError {
    ServiceError::Backend(format!(
        "Waze did not show what was expected (step {step}); it was not completed"
    ))
}

fn out_of_time() -> ServiceError {
    ServiceError::Timeout("Waze took too long".into())
}

fn no_route() -> ServiceError {
    ServiceError::NotFound(NO_ROUTE.into())
}

fn has_stop() -> ServiceError {
    ServiceError::InvalidArgument(
        "Waze offers no further stop; it takes one per route, so remove the present one first"
            .into(),
    )
}

fn unsure() -> ServiceError {
    ServiceError::Backend(
        "it is not known whether the report went out; do not send it again, look at Waze".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(texts: &[&[&str]]) -> Vec<Row<Vec<String>>> {
        let what = |t: &&[&str]| t.iter().map(|s| (*s).to_owned()).collect();
        texts
            .iter()
            .map(|t| Row {
                node: 0,
                what: what(t),
            })
            .collect()
    }

    #[test]
    fn only_a_clear_result_is_chosen() {
        let rows = rows(&[
            &["Joe's Diner", "12 Oak St, Springfield"],
            &["Joe's Diner", "400 Elm Ave, Springfield"],
            &["Joe's Diner Supplies", "9 Pine Rd"],
            &["Lake Park", "1 Lake Rd"],
        ]);
        assert_eq!(choose(&rows, "joes diner", None), None);
        assert_eq!(choose(&rows, "Joe's Diner", Some("400 Elm Ave")), Some(1));
        assert_eq!(choose(&rows, "Joe's Diner", Some("77 Elm Ave")), None);
        assert_eq!(choose(&rows, "lake park", None), Some(3));
        assert_eq!(choose(&rows, "supplies", None), Some(2));
        assert_eq!(choose(&rows, "river", None), None);
        assert_eq!(choose(&rows, "?", None), None);
    }
}
