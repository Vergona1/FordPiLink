//! The phone book held by the car: lookup by number and fuzzy name search,
//! with a cache file that survives a power cut.
//!
//! Contacts are personal data. They stay on the device, the cache file is
//! written with mode 0600, and nothing here logs a name or a number.

use std::path::Path;

use carlink_core::{Contact, fsutil};

use crate::error::PhoneError;
use crate::number;

/// Most results a search returns.
pub const MAX_RESULTS: usize = 50;

/// The contacts downloaded from the phone (or loaded from the cache).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContactBook {
    contacts: Vec<Contact>,
}

impl ContactBook {
    /// An empty book.
    pub fn new() -> Self {
        Self::default()
    }

    /// A book with the given contacts.
    pub fn from_contacts(contacts: Vec<Contact>) -> Self {
        Self { contacts }
    }

    /// Loads the cache. A missing or unreadable cache yields an empty book:
    /// the cache is an optimisation, never a reason to fail.
    pub fn load(path: &Path) -> Self {
        match fsutil::read_optional(path) {
            Ok(Some(bytes)) => match serde_json::from_slice::<Vec<Contact>>(&bytes) {
                Ok(contacts) => Self { contacts },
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
        let bytes = serde_json::to_vec(&self.contacts)
            .map_err(|e| PhoneError::Start(format!("phone book encoding: {e}")))?;
        fsutil::write_atomic_private(path, &bytes)?;
        Ok(())
    }

    /// Replaces the whole book (after a PBAP download).
    pub fn replace(&mut self, contacts: Vec<Contact>) {
        self.contacts = contacts;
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
        self.contacts.iter().find_map(|c| {
            c.numbers
                .iter()
                .any(|n| number::match_key(&n.number).as_deref() == Some(key.as_str()))
                .then(|| c.name.clone())
        })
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

    #[test]
    fn replace_swaps_the_book() {
        let mut b = book();
        b.replace(vec![contact("Only", &["1"])]);
        assert_eq!(b.len(), 1);
        assert!(!b.is_empty());
        assert_eq!(b.find("only", 5)[0].name, "Only");
        assert!(b.find("mom", 5).is_empty());
    }
}
