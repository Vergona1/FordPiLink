//! Destination search: the text being typed, debounced autocomplete, and the
//! answer bookkeeping (spec 09 section 4.3).
//!
//! * Every keystroke updates the field at once; nothing waits on the network.
//! * An autocomplete request goes out only after [`DEBOUNCE_MS`] without typing
//!   and with at least [`MIN_CHARS`] characters.
//! * Answers that belong to an older text are dropped.
//! * Results are cached per exact text, least recently used first out, at most
//!   [`CACHE_CAP`] entries, so a backspace shows the previous rows immediately.

use carlink_core::{PlaceSuggestion, ShellCommand, ipc::DestinationInput};

/// Quiet time after the last keystroke before a request is sent, ms.
pub const DEBOUNCE_MS: u64 = 300;
/// Shortest text that is sent for autocomplete.
pub const MIN_CHARS: usize = 3;
/// Cached answers kept.
pub const CACHE_CAP: usize = 200;
/// A request without an answer after this long is given up and may be sent again, ms.
pub const PENDING_TIMEOUT_MS: u64 = 5_000;

/// The same destination again within this time is the same tap, unless the first one
/// was answered, ms. An app that has to start first takes almost as long.
pub const ASK_AGAIN_MS: u64 = 30_000;

/// State of one search screen visit.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchModel {
    text: String,
    session: String,
    dirty_since: Option<u64>,
    /// The request in flight: its id and the text it was for.
    pending: Option<(u64, String)>,
    /// When the request in flight was sent, ms.
    pending_since: u64,
    cache: Vec<(String, Vec<PlaceSuggestion>)>,
    rows: Vec<PlaceSuggestion>,
    /// The destination on its way to the navigation app, and since when.
    asked: Option<(DestinationInput, u64)>,
}

impl SearchModel {
    /// An empty search in autocomplete session `session`.
    pub fn new(session: impl Into<String>) -> Self {
        Self {
            text: String::new(),
            session: session.into(),
            dirty_since: None,
            pending: None,
            pending_since: 0,
            cache: Vec::new(),
            rows: Vec::new(),
            asked: None,
        }
    }

    /// Whether to send `input` now: `false` while the same one is on its way.
    pub fn ask(&mut self, input: &DestinationInput, now_ms: u64) -> bool {
        let under_way = self.asked.as_ref().is_some_and(|(asked, since)| {
            asked == input && now_ms.saturating_sub(*since) < ASK_AGAIN_MS
        });
        if !under_way {
            self.asked = Some((input.clone(), now_ms));
        }
        !under_way
    }

    /// The driver was told something at `at_ms`: what was asked for before that can
    /// be asked for again.
    pub fn told(&mut self, at_ms: u64) {
        self.asked.take_if(|(_, since)| at_ms > *since);
    }

    /// Milliseconds left before the pending autocomplete request is sent, `None`
    /// when nothing waits for the debounce.
    pub fn debounce_left(&self, now_ms: u64) -> Option<u64> {
        let since = self.dirty_since?;
        Some(DEBOUNCE_MS.saturating_sub(now_ms.saturating_sub(since)))
    }

    /// Forgets the request in flight, for example when the daemon link dropped.
    /// The text is asked for again after the debounce.
    pub fn drop_pending(&mut self, now_ms: u64) {
        if self.pending.take().is_some() {
            self.dirty_since = Some(now_ms);
        }
    }

    /// The text in the field.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The autocomplete session id.
    pub fn session(&self) -> &str {
        &self.session
    }

    /// The autocomplete rows for the current text.
    pub fn rows(&self) -> &[PlaceSuggestion] {
        &self.rows
    }

    /// Replaces the field text after a key press. `now_ms` is the monotonic clock.
    pub fn set_text(&mut self, text: String, now_ms: u64) {
        if text == self.text {
            return;
        }
        self.rows = match self.cached(&text) {
            Some(index) => {
                // Used again: the entry moves to the young end of the cache.
                let entry = self.cache.remove(index);
                let rows = entry.1.clone();
                self.cache.push(entry);
                rows
            }
            None => Vec::new(),
        };
        self.text = text;
        self.dirty_since = Some(now_ms);
    }

    /// Empties the field and forgets the rows.
    pub fn clear(&mut self, now_ms: u64) {
        self.set_text(String::new(), now_ms);
        self.rows.clear();
    }

    /// The request to send now, if the debounce has elapsed. `request_id` is the
    /// id the caller allocated for it; the answer must echo it.
    pub fn due_request(&mut self, now_ms: u64, request_id: u64) -> Option<ShellCommand> {
        // An answer that never came is given up on, so the text can be asked again.
        if self.pending.is_some() && now_ms.saturating_sub(self.pending_since) >= PENDING_TIMEOUT_MS
        {
            self.drop_pending(now_ms);
        }
        let since = self.dirty_since?;
        if now_ms.saturating_sub(since) < DEBOUNCE_MS {
            return None;
        }
        self.dirty_since = None;
        if self.text.chars().count() < MIN_CHARS {
            self.rows.clear();
            return None;
        }
        if self.cached(&self.text).is_some() {
            return None;
        }
        if self.pending.as_ref().is_some_and(|(_, t)| *t == self.text) {
            return None;
        }
        self.pending = Some((request_id, self.text.clone()));
        self.pending_since = now_ms;
        Some(ShellCommand::Suggest {
            request_id,
            text: self.text.clone(),
            session: self.session.clone(),
        })
    }

    /// An autocomplete answer arrived. Returns `true` when it was for the text now
    /// in the field and the rows changed.
    pub fn on_answer(&mut self, request_id: u64, items: Vec<PlaceSuggestion>) -> bool {
        let Some((id, text)) = self.pending.clone() else {
            return false;
        };
        if id != request_id {
            return false;
        }
        self.pending = None;
        self.cache_put(text.clone(), items.clone());
        if text == self.text {
            self.rows = items;
            true
        } else {
            false
        }
    }

    /// The command for typing a free-text destination and pressing Go, or `None`
    /// when the field is blank.
    pub fn submit(&self) -> Option<DestinationInput> {
        let text = self.text.trim();
        (!text.is_empty()).then(|| DestinationInput::Text {
            text: text.to_owned(),
        })
    }

    /// The destination for picking row `index`, or `None` when there is no such row.
    pub fn pick(&self, index: usize) -> Option<DestinationInput> {
        let suggestion = self.rows.get(index)?.clone();
        Some(DestinationInput::Suggestion {
            suggestion,
            session: self.session.clone(),
        })
    }

    /// Index of the cached answer for `text`. The cache runs from the least to the
    /// most recently used entry.
    fn cached(&self, text: &str) -> Option<usize> {
        self.cache.iter().position(|(t, _)| t == text)
    }

    fn cache_put(&mut self, text: String, items: Vec<PlaceSuggestion>) {
        self.cache.retain(|(t, _)| *t != text);
        self.cache.push((text, items));
        if self.cache.len() > CACHE_CAP {
            let excess = self.cache.len() - CACHE_CAP;
            self.cache.drain(..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(title: &str) -> PlaceSuggestion {
        PlaceSuggestion {
            title: title.into(),
            subtitle: None,
            location: None,
            place_id: None,
            distance_m: None,
        }
    }

    fn typed(model: &mut SearchModel, text: &str, now: u64) {
        model.set_text(text.to_owned(), now);
    }

    #[test]
    fn requests_wait_for_the_debounce() {
        let mut m = SearchModel::new("s1");
        typed(&mut m, "fra", 1000);
        assert!(m.due_request(1000 + DEBOUNCE_MS - 1, 1).is_none());
        let cmd = m.due_request(1000 + DEBOUNCE_MS, 1).expect("due");
        assert_eq!(
            cmd,
            ShellCommand::Suggest {
                request_id: 1,
                text: "fra".into(),
                session: "s1".into()
            }
        );
        // Nothing more until the user types again.
        assert!(m.due_request(9999, 2).is_none());
    }

    #[test]
    fn a_destination_is_asked_for_once_until_the_answer() {
        let text = |text: &str| DestinationInput::Text { text: text.into() };
        let mut m = SearchModel::new("s");
        assert!(m.ask(&text("a"), 100));
        assert!(!m.ask(&text("a"), 5_000), "an impatient second tap");
        assert!(m.ask(&text("b"), 5_100), "another place is meant");
        m.told(5_100);
        assert!(!m.ask(&text("b"), 5_200));
        m.told(5_300);
        assert!(m.ask(&text("b"), 5_400));
        assert!(m.ask(&text("b"), 5_400 + ASK_AGAIN_MS));
    }

    #[test]
    fn typing_restarts_the_debounce() {
        let mut m = SearchModel::new("s");
        typed(&mut m, "fra", 0);
        typed(&mut m, "fran", 250);
        assert!(m.due_request(300, 1).is_none(), "the last key was at 250");
        assert!(m.due_request(550, 1).is_some());
    }

    #[test]
    fn short_text_is_never_sent() {
        let mut m = SearchModel::new("s");
        typed(&mut m, "fr", 0);
        assert!(m.due_request(DEBOUNCE_MS, 1).is_none());
        // Three characters, counting the space, are enough.
        typed(&mut m, "fr ", 1000);
        assert!(m.due_request(1000 + DEBOUNCE_MS, 2).is_some());
    }

    #[test]
    fn answers_for_the_current_text_fill_the_rows() {
        let mut m = SearchModel::new("s");
        typed(&mut m, "coffee", 0);
        m.due_request(DEBOUNCE_MS, 5).expect("request");
        assert!(m.on_answer(5, vec![row("Main Street Coffee")]));
        assert_eq!(m.rows()[0].title, "Main Street Coffee");
    }

    #[test]
    fn stale_answers_are_ignored_but_cached() {
        let mut m = SearchModel::new("s");
        typed(&mut m, "cof", 0);
        m.due_request(DEBOUNCE_MS, 1).expect("request");
        typed(&mut m, "coff", 400);
        // The answer for "cof" arrives after the user typed on.
        assert!(!m.on_answer(1, vec![row("Cofer")]));
        assert!(m.rows().is_empty());
        // Going back to "cof" shows the cached rows at once.
        typed(&mut m, "cof", 500);
        assert_eq!(m.rows()[0].title, "Cofer");
        assert!(
            m.due_request(500 + DEBOUNCE_MS, 2).is_none(),
            "cached text is not re-requested"
        );
    }

    #[test]
    fn answers_with_unknown_ids_are_dropped() {
        let mut m = SearchModel::new("s");
        typed(&mut m, "pizza", 0);
        m.due_request(DEBOUNCE_MS, 9).expect("request");
        assert!(!m.on_answer(8, vec![row("Old")]));
        assert!(m.rows().is_empty());
        assert!(m.on_answer(9, vec![row("Pizza Place")]));
    }

    #[test]
    fn same_text_is_not_requested_twice_while_in_flight() {
        let mut m = SearchModel::new("s");
        typed(&mut m, "pizza", 0);
        assert!(m.due_request(DEBOUNCE_MS, 1).is_some());
        typed(&mut m, "pizzaa", 400);
        typed(&mut m, "pizza", 500);
        assert!(m.due_request(500 + DEBOUNCE_MS, 2).is_none());
    }

    #[test]
    fn cache_is_bounded() {
        let mut m = SearchModel::new("s");
        for i in 0..(CACHE_CAP + 5) {
            let text = format!("abc{i:04}");
            typed(&mut m, &text, 0);
            m.due_request(DEBOUNCE_MS, i as u64).expect("request");
            m.on_answer(i as u64, vec![row(&text)]);
        }
        assert!(m.cached("abc0000").is_none());
        assert!(m.cached(&format!("abc{:04}", CACHE_CAP + 4)).is_some());
        assert!(m.cache.len() <= CACHE_CAP);
    }

    #[test]
    fn a_text_that_is_used_again_stays_cached() {
        let mut m = SearchModel::new("s");
        let ask = |m: &mut SearchModel, i: usize| {
            let text = format!("abc{i:04}");
            typed(m, &text, 0);
            m.due_request(DEBOUNCE_MS, i as u64).expect("request");
            m.on_answer(i as u64, vec![row(&text)]);
        };
        for i in 0..CACHE_CAP {
            ask(&mut m, i);
        }
        // Back to the oldest text, then one more answer: the second oldest goes.
        typed(&mut m, "abc0000", 0);
        assert_eq!(m.rows()[0].title, "abc0000");
        ask(&mut m, CACHE_CAP);
        assert_eq!(m.cache.len(), CACHE_CAP);
        assert!(m.cached("abc0000").is_some());
        assert!(m.cached("abc0001").is_none());
        assert!(m.cached("abc0002").is_some());
    }

    #[test]
    fn submit_trims_and_skips_blank() {
        let mut m = SearchModel::new("s");
        assert_eq!(m.submit(), None);
        typed(&mut m, "   ", 0);
        assert_eq!(m.submit(), None);
        typed(&mut m, "  1600 Pennsylvania Ave ", 0);
        assert_eq!(
            m.submit(),
            Some(DestinationInput::Text {
                text: "1600 Pennsylvania Ave".into()
            })
        );
    }

    #[test]
    fn pick_carries_the_session() {
        let mut m = SearchModel::new("sess-9");
        typed(&mut m, "gas", 0);
        m.due_request(DEBOUNCE_MS, 1).expect("request");
        m.on_answer(1, vec![row("Gas Station")]);
        assert!(m.pick(5).is_none());
        match m.pick(0) {
            Some(DestinationInput::Suggestion {
                suggestion,
                session,
            }) => {
                assert_eq!(suggestion.title, "Gas Station");
                assert_eq!(session, "sess-9");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_request_without_an_answer_is_sent_again_after_the_timeout() {
        let mut m = SearchModel::new("s");
        typed(&mut m, "pizza", 0);
        // Sent at the end of the debounce; the timeout counts from there.
        let sent_at = DEBOUNCE_MS;
        assert!(m.due_request(sent_at, 1).is_some());
        // Still waiting shortly before the timeout: nothing new is sent.
        assert!(m.due_request(sent_at + PENDING_TIMEOUT_MS - 1, 2).is_none());
        // The answer never came: the text is due again after one more debounce.
        assert!(m.due_request(sent_at + PENDING_TIMEOUT_MS, 3).is_none());
        let again = m
            .due_request(sent_at + PENDING_TIMEOUT_MS + DEBOUNCE_MS, 3)
            .expect("re-sent");
        assert!(matches!(again, ShellCommand::Suggest { request_id: 3, .. }));
        // The late answer to the first request is now ignored.
        assert!(!m.on_answer(1, vec![row("Late")]));
    }

    #[test]
    fn dropping_the_link_forgets_the_request_in_flight() {
        let mut m = SearchModel::new("s");
        typed(&mut m, "cafe", 0);
        assert!(m.due_request(DEBOUNCE_MS, 1).is_some());
        m.drop_pending(1_000);
        assert_eq!(m.debounce_left(1_000), Some(DEBOUNCE_MS));
        assert!(m.due_request(1_000 + DEBOUNCE_MS, 2).is_some());
    }

    #[test]
    fn clear_forgets_text_and_rows() {
        let mut m = SearchModel::new("s");
        typed(&mut m, "abcd", 0);
        m.due_request(DEBOUNCE_MS, 1).expect("request");
        m.on_answer(1, vec![row("Abcd Road")]);
        m.clear(2000);
        assert_eq!(m.text(), "");
        assert!(m.rows().is_empty());
    }
}
