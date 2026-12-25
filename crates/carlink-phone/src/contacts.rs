//! The phone book held by the car: lookup by number and fuzzy name search,
//! with a cache file that survives a power cut.
//!
//! Contacts are personal data. They stay on the device, the cache file is
//! written with mode 0600, and nothing here logs a name or a number.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use carlink_core::{Contact, fsutil};

use crate::error::PhoneError;
use crate::number;

/// Most results a search returns.
pub const MAX_RESULTS: usize = 50;

/// Longest list of all contacts, in bytes. It has to fit in one message to the
/// screen ([`carlink_core::ipc::MAX_LINE_BYTES`]).
const MAX_LIST_BYTES: usize = 200 * 1024;

/// The contacts downloaded from the phone (or loaded from the cache). Cheap to clone.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContactBook {
    contacts: Arc<Vec<Contact>>,
    /// The place of the first contact with a number, by its [`number::match_key`]: a
    /// call that rings has its name at once.
    by_number: Arc<HashMap<String, usize>>,
}

impl ContactBook {
    /// An empty book.
    pub fn new() -> Self {
        Self::default()
    }

    /// A book with the given contacts.
    pub fn from_contacts(contacts: Vec<Contact>) -> Self {
        let mut by_number = HashMap::new();
        for (place, contact) in contacts.iter().enumerate() {
            let keys = contact.numbers.iter();
            for key in keys.filter_map(|n| number::match_key(&n.number)) {
                by_number.entry(key).or_insert(place);
            }
        }
        Self {
            contacts: Arc::new(contacts),
            by_number: Arc::new(by_number),
        }
    }

    /// Loads the cache. A missing or unreadable cache yields an empty book:
    /// the cache is an optimisation, never a reason to fail.
    pub fn load(path: &Path) -> Self {
        match fsutil::read_optional(path) {
            Ok(Some(bytes)) => match serde_json::from_slice::<Vec<Contact>>(&bytes) {
                Ok(contacts) => Self::from_contacts(contacts),
                Err(_) => {
                    tracing::warn!("phone book cache is unreadable; starting empty");
                    Self::new()
                }
            },
            Ok(None) => Self::new(),
            Err(e) => {
                tracing::warn!(error = %e, "phone book cache could not be read");
                Self::new()
            }
        }
    }

    /// Writes the cache atomically with mode 0600.
    pub fn save(&self, path: &Path) -> Result<(), PhoneError> {
        let bytes = serde_json::to_vec(&*self.contacts)
            .map_err(|e| PhoneError::Start(format!("phone book encoding: {e}")))?;
        fsutil::write_atomic_private(path, &bytes)?;
        Ok(())
    }

    /// Everybody by name, without the postal addresses.
    pub fn all(&self) -> Vec<Contact> {
        let mut sorted: Vec<(String, &Contact)> = self
            .contacts
            .iter()
            .map(|c| (c.name.to_lowercase(), c))
            .collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let mut bytes = 0;
        sorted
            .into_iter()
            .map(|(_, c)| c)
            .take_while(|c| {
                // With what the message adds to them.
                let numbers = c.numbers.iter();
                let numbers = numbers.map(|n| 32 + n.label.len() + n.number.len());
                bytes += 48 + c.name.len() + numbers.sum::<usize>();
                bytes <= MAX_LIST_BYTES
            })
            .map(|c| Contact {
                address: None,
                ..c.clone()
            })
            .collect()
    }

    /// Number of contacts.
    pub fn len(&self) -> usize {
        self.contacts.len()
    }

    /// `true` when there are no contacts.
    pub fn is_empty(&self) -> bool {
        self.contacts.is_empty()
    }

    /// The name of the contact that owns `number`, matching the last ten digits.
    pub fn name_for_number(&self, number_text: &str) -> Option<String> {
        let key = number::match_key(number_text)?;
        let place = *self.by_number.get(&key)?;
        self.contacts.get(place).map(|c| c.name.clone())
    }

    /// Fuzzy search by name (and by digits for numbers), best match first.
    /// `limit` is capped at [`MAX_RESULTS`].
    pub fn find(&self, query: &str, limit: usize) -> Vec<Contact> {
        let limit = limit.clamp(1, MAX_RESULTS);
        let tokens = words(query);
        let query_digits = number::digits(query);
        if tokens.is_empty() && query_digits.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<(u32, &Contact)> = self
            .contacts
            .iter()
            .filter_map(|c| {
                let s = score(c, &tokens, &query_digits);
                (s > 0).then_some((s, c))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, c)| c.clone())
            .collect()
    }
}

/// Lower-cased alphanumeric words of a text.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Relevance of one contact to a query; 0 means no match.
fn score(c: &Contact, tokens: &[String], query_digits: &str) -> u32 {
    let name_words = words(&c.name);
    let mut best = 0;
    if !tokens.is_empty() {
        if !name_words.is_empty() && name_words == tokens {
            best = best.max(100);
        } else if !name_words.is_empty()
            && tokens
                .iter()
                .all(|t| name_words.iter().any(|w| w.starts_with(t.as_str())))
        {
            best = best.max(80);
            if name_words
                .first()
                .is_some_and(|w| w.starts_with(tokens[0].as_str()))
            {
                best += 5;
            }
        } else {
            let lowered = c.name.to_lowercase();
            if tokens.iter().all(|t| lowered.contains(t.as_str())) {
                best = best.max(50);
            }
        }
    }
    if !query_digits.is_empty() && query_digits.len() >= 3 {
        let hit = c
            .numbers
            .iter()
            .any(|n| number::digits(&n.number).contains(query_digits));
        if hit {
            best = best.max(60);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::PhoneNumber;

    fn contact(name: &str, numbers: &[&str]) -> Contact {
        Contact {
            name: name.into(),
            numbers: numbers
                .iter()
                .map(|n| PhoneNumber {
                    label: "mobile".into(),
                    number: (*n).into(),
                })
                .collect(),
            address: None,
        }
    }

    fn book() -> ContactBook {
        ContactBook::from_contacts(vec![
            contact("Ana Lopez", &["+1 (555) 010-2030"]),
            contact("Bob Stone", &["555-0199"]),
            contact("Anabel Ruiz", &["555-7777"]),
            contact("Mom", &["555-1000"]),
        ])
    }

    #[test]
    fn finds_by_number_ignoring_formatting_and_country() {
        let b = book();
        assert_eq!(
            b.name_for_number("5550102030").as_deref(),
            Some("Ana Lopez")
        );
        assert_eq!(
            b.name_for_number("15550102030").as_deref(),
            Some("Ana Lopez")
        );
        assert_eq!(b.name_for_number("555 0199").as_deref(), Some("Bob Stone"));
        assert_eq!(b.name_for_number("999"), None);
        assert_eq!(b.name_for_number("unknown"), None);
    }

    #[test]
    fn the_whole_book_is_by_name_and_fits_in_one_message() {
        let names: Vec<String> = book().all().into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["Ana Lopez", "Anabel Ruiz", "Bob Stone", "Mom"]);
        let many = |n: usize| {
            let one = |i| contact(&format!("Somebody {i:05}"), &["+1 555 010 2030"]);
            ContactBook::from_contacts((0..n).map(one).collect()).all()
        };
        assert_eq!(many(900).len(), 900);
        let line = serde_json::to_string(&many(5_000)).unwrap();
        assert!(line.len() + 100 < carlink_core::ipc::MAX_LINE_BYTES);
        // A search for nothing is no list: the first of it might be called.
        assert!(book().find("", 5).is_empty());
    }

    #[test]
    fn exact_name_ranks_first() {
        let b = book();
        let hits = b.find("mom", 5);
        assert_eq!(hits[0].name, "Mom");
    }

    #[test]
    fn prefix_and_case_insensitive_search() {
        let b = book();
        let names: Vec<String> = b.find("ANA", 10).into_iter().map(|c| c.name).collect();
        assert_eq!(
            names,
            vec!["Ana Lopez".to_owned(), "Anabel Ruiz".to_owned()]
        );
        let names: Vec<String> = b
            .find("stone bob", 10)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["Bob Stone".to_owned()]);
    }

    #[test]
    fn substring_and_digit_matches() {
        let b = book();
        assert_eq!(b.find("opez", 5)[0].name, "Ana Lopez");
        assert_eq!(b.find("0199", 5)[0].name, "Bob Stone");
        assert!(b.find("zzz", 5).is_empty());
        assert!(b.find("  ", 5).is_empty());
    }

    #[test]
    fn limit_is_respected_and_capped() {
        let many: Vec<Contact> = (0..80).map(|i| contact(&format!("Sam {i}"), &[])).collect();
        let b = ContactBook::from_contacts(many);
        assert_eq!(b.find("sam", 3).len(), 3);
        assert_eq!(b.find("sam", 1000).len(), MAX_RESULTS);
        assert_eq!(b.find("sam", 0).len(), 1);
    }

    #[test]
    fn cache_round_trips_privately() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.json");
        let b = book();
        b.save(&path).unwrap();
        let loaded = ContactBook::load(&path);
        assert_eq!(loaded, b);
        assert_eq!(loaded.len(), 4);
    }

    #[test]
    fn corrupt_or_missing_cache_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("none.json");
        assert!(ContactBook::load(&missing).is_empty());
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, b"{ not json").unwrap();
        assert!(ContactBook::load(&bad).is_empty());
    }
}
