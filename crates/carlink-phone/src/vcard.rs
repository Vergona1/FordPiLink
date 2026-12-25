//! PBAP vCard parsing (vCard 2.1 and 3.0 as the phone sends them).
//!
//! Only the fields the car needs are read: `FN`, `N`, `TEL` (with its type
//! label) and the first `ADR`. Everything else is skipped. The parser is
//! tolerant: a malformed property is dropped, never the whole phone book, and
//! the input size and contact count are capped so a misbehaving phone cannot
//! grow memory without bound.
//!
//! The call history comes as cards too: whose call it was, and in
//! `X-IRMC-CALL-DATETIME` when and which way it went.

use carlink_core::{CallKind, CallRecord, Contact, PhoneNumber};

use crate::number;

/// Largest phone-book payload accepted, bytes.
pub const MAX_VCARD_BYTES: usize = 8 * 1024 * 1024;
/// Most contacts kept from one payload.
pub const MAX_CONTACTS: usize = 5_000;
/// Most numbers kept per contact.
const MAX_NUMBERS: usize = 8;

/// Parses a payload with any number of vCards. Returns at most
/// [`MAX_CONTACTS`] contacts, in file order.
pub fn parse_vcards(text: &str) -> Vec<Contact> {
    cards(text, MAX_CONTACTS, Card::finish)
}

/// Parses a call history, at most `max` calls in the order of the phone.
pub fn parse_calls(text: &str, max: usize) -> Vec<CallRecord> {
    cards(text, max, Card::into_call)
}

/// What `finish` makes of each complete card, at most `max` of them.
fn cards<T>(text: &str, max: usize, finish: impl Fn(Card) -> Option<T>) -> Vec<T> {
    let text = if text.len() > MAX_VCARD_BYTES {
        // Cut on a character boundary, then keep only complete cards.
        let mut end = MAX_VCARD_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    } else {
        text
    };

    let mut out = Vec::new();
    let mut card: Option<Card> = None;
    for line in logical_lines(text) {
        let Some(prop) = Property::parse(&line) else {
            continue;
        };
        match prop.name.as_str() {
            "BEGIN" => card = Some(Card::default()),
            "END" => {
                if let Some(done) = card.take().and_then(&finish) {
                    out.push(done);
                    if out.len() >= max {
                        break;
                    }
                }
            }
            _ => {
                if let Some(c) = card.as_mut() {
                    c.apply(&prop);
                }
            }
        }
    }
    out
}

/// Joins folded lines (a line starting with a space or tab continues the
/// previous one) and quoted-printable soft breaks (a line ending in `=`).
fn logical_lines(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let folded = raw.starts_with([' ', '\t']);
        match out.last_mut() {
            Some(last) if folded || soft_break(last) => {
                let continues = soft_break(last);
                if continues {
                    last.pop(); // the '=' that marked a quoted-printable soft break
                }
                // The single whitespace character of a fold is not content.
                last.push_str(if folded { &raw[1..] } else { raw });
            }
            _ => out.push(raw.to_owned()),
        }
    }
    out
}

/// `true` when the line is quoted-printable and ends in `=` (a soft break).
fn soft_break(line: &str) -> bool {
    line.ends_with('=')
        && line
            .split_once(':')
            .is_some_and(|(head, _)| head.to_ascii_uppercase().contains("QUOTED-PRINTABLE"))
}

/// A parsed content line.
#[derive(Debug)]
struct Property {
    name: String,
    /// Upper-cased parameter tokens: `TYPE=CELL,VOICE` becomes
    /// `TYPE=CELL` and `VOICE` as separate entries, a bare `CELL` stays `CELL`.
    params: Vec<String>,
    value: String,
}

impl Property {
    fn parse(line: &str) -> Option<Self> {
        let (head, value) = line.split_once(':')?;
        let mut parts = head.split(';');
        let raw_name = parts.next()?.trim();
        // Strip an item group: "item1.TEL" -> "TEL".
        let name = raw_name
            .rsplit('.')
            .next()
            .unwrap_or(raw_name)
            .trim()
            .to_ascii_uppercase();
        if name.is_empty() {
            return None;
        }
        let mut params = Vec::new();
        for p in parts {
            let p = p.trim().to_ascii_uppercase();
            if let Some(list) = p.strip_prefix("TYPE=") {
                params.extend(list.split(',').map(|t| t.trim().to_owned()));
            } else if let Some(enc) = p.strip_prefix("ENCODING=") {
                params.push(format!("ENCODING={enc}"));
            } else if !p.contains('=') {
                params.push(p);
            }
        }
        let value = if params.iter().any(|p| p == "ENCODING=QUOTED-PRINTABLE") {
            decode_quoted_printable(value)
        } else {
            value.to_owned()
        };
        Some(Self {
            name,
            params,
            value,
        })
    }

    fn has_param(&self, token: &str) -> bool {
        self.params.iter().any(|p| p == token)
    }
}

#[derive(Debug, Default)]
struct Card {
    full_name: Option<String>,
    structured: Option<String>,
    numbers: Vec<PhoneNumber>,
    address: Option<String>,
    /// Which way a call of the history went, and when: [`clock_ms`].
    call: Option<(CallKind, Option<(u64, bool)>)>,
}

impl Card {
    fn apply(&mut self, prop: &Property) {
        match prop.name.as_str() {
            "FN" => {
                let v = unescape(&prop.value);
                if !v.trim().is_empty() && self.full_name.is_none() {
                    self.full_name = Some(v.trim().to_owned());
                }
            }
            "N" => {
                let parts = split_structured(&prop.value);
                // N = family;given;additional;prefixes;suffixes
                let get = |i: usize| parts.get(i).map(|s| unescape(s)).unwrap_or_default();
                let joined = [get(3), get(1), get(2), get(0), get(4)]
                    .into_iter()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                if !joined.is_empty() && self.structured.is_none() {
                    self.structured = Some(joined);
                }
            }
            "TEL" => {
                if self.numbers.len() >= MAX_NUMBERS {
                    return;
                }
                let number = unescape(&prop.value).trim().to_owned();
                if number.is_empty() {
                    return;
                }
                self.numbers.push(PhoneNumber {
                    label: label_of(prop),
                    number,
                });
            }
            "ADR" => {
                if self.address.is_some() {
                    return;
                }
                let parts = split_structured(&prop.value);
                // ADR = pobox;extended;street;locality;region;postal;country
                let text = parts
                    .iter()
                    .skip(2)
                    .map(|s| unescape(s).trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ");
                if !text.is_empty() {
                    self.address = Some(text);
                }
            }
            "X-IRMC-CALL-DATETIME" => {
                let is = |kind| prop.has_param(kind);
                let kind = if is("MISSED") {
                    CallKind::Missed
                } else if is("RECEIVED") {
                    CallKind::Incoming
                } else if is("DIALED") {
                    CallKind::Outgoing
                } else {
                    CallKind::Unknown
                };
                self.call.get_or_insert((kind, clock_ms(&prop.value)));
            }
            _ => {}
        }
    }

    fn finish(self) -> Option<Contact> {
        let name = self
            .full_name
            .or(self.structured)
            .or_else(|| self.numbers.first().map(|n| n.number.clone()))?;
        if name.trim().is_empty() {
            return None;
        }
        Some(Contact {
            name,
            numbers: self.numbers,
            address: self.address,
        })
    }
}

impl Card {
    /// A card that tells nothing, neither who nor when, is no call.
    fn into_call(self) -> Option<CallRecord> {
        let number = self.numbers.into_iter().next().map(|n| n.number);
        // Some phones write the number, or nothing, where a name belongs.
        let is_name = |name: &String| name.chars().any(char::is_alphabetic);
        let name = self.full_name.filter(is_name);
        let name = name.or(self.structured.filter(is_name));
        let (kind, at) = self.call.unwrap_or_default();
        if name.is_none() && number.is_none() && at.is_none() {
            return None;
        }
        Some(CallRecord {
            name,
            number: number.filter(|n| number::match_key(n).is_some()),
            kind,
            at_clock_ms: at.map(|(ms, _)| ms),
            at_utc: at.is_some_and(|(_, utc)| utc),
        })
    }
}

/// `20261007T111657`, or the same with a `Z` for UTC, as milliseconds since the
/// start of 1970 on that clock. The seconds may be missing.
fn clock_ms(text: &str) -> Option<(u64, bool)> {
    let text = text.trim();
    let (text, utc) = match text.strip_suffix(['Z', 'z']) {
        Some(rest) => (rest, true),
        None => (text, false),
    };
    let plain: String = text.chars().filter(|c| !matches!(c, '-' | ':')).collect();
    let (date, time) = plain.split_once(['T', 't'])?;
    let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if date.len() != 8 || !matches!(time.len(), 4 | 6) || !all_digits(date) || !all_digits(time) {
        return None;
    }
    let part = |s: &str| s.parse::<u64>().ok();
    let (year, month, day) = (part(&date[..4])?, part(&date[4..6])?, part(&date[6..])?);
    let (hour, minute) = (part(&time[..2])?, part(&time[2..4])?);
    let second = if time.len() == 6 {
        part(&time[4..])?
    } else {
        0
    };
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let month_days = match month {
        2 => 28 + u64::from(leap),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if year < 1970 || day == 0 || day > month_days || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days since 1970-01-01, counted in years that begin in March.
    let (y, m) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
    let seconds = ((days * 24 + hour) * 60 + minute) * 60 + second;
    Some((seconds * 1_000, utc))
}

/// Maps the TYPE tokens of a `TEL` to the label the UI shows.
fn label_of(prop: &Property) -> String {
    if prop.has_param("CELL") || prop.has_param("MOBILE") {
        "mobile".into()
    } else if prop.has_param("HOME") {
        "home".into()
    } else if prop.has_param("WORK") {
        "work".into()
    } else {
        String::new()
    }
}

/// Splits on unescaped `;`, keeping the escapes for [`unescape`].
fn split_structured(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                cur.push('\\');
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            ';' => out.push(std::mem::take(&mut cur)),
            other => cur.push(other),
        }
    }
    out.push(cur);
    out
}

/// Resolves vCard escapes (`\,` `\;` `\\` `\n`).
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push(' '),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// Decodes quoted-printable text as UTF-8 (lossy on invalid sequences).
fn decode_quoted_printable(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ana Lopez\r\nN:Lopez;Ana;;;\r\n\
TEL;TYPE=CELL,VOICE:+1 (555) 010-2030\r\nTEL;TYPE=HOME:555-0199\r\n\
ADR;TYPE=HOME:;;12 Oak St;Springfield;IL;62701;USA\r\nEND:VCARD\r\n";

    #[test]
    fn parses_a_typical_card() {
        let cards = parse_vcards(SAMPLE);
        assert_eq!(cards.len(), 1);
        let c = &cards[0];
        assert_eq!(c.name, "Ana Lopez");
        assert_eq!(c.numbers.len(), 2);
        assert_eq!(c.numbers[0].label, "mobile");
        assert_eq!(c.numbers[0].number, "+1 (555) 010-2030");
        assert_eq!(c.numbers[1].label, "home");
        assert_eq!(
            c.address.as_deref(),
            Some("12 Oak St, Springfield, IL, 62701, USA")
        );
    }

    /// Made-up calls in the form an iPhone sends them.
    const CALLS: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:\r\nN:\r\nTEL;TYPE=CELL:+15550102030\r\n\
X-IRMC-CALL-DATETIME;MISSED:20261007T000005\r\nEND:VCARD\r\n\
BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ana Lopez\r\nTEL:5550199\r\n\
X-IRMC-CALL-DATETIME;TYPE=DIALED:20261006T235959\r\nEND:VCARD\r\n\
BEGIN:VCARD\r\nVERSION:3.0\r\nN:+15550102030\r\nTEL:\r\n\
X-IRMC-CALL-DATETIME;RECEIVED:20260301T1200Z\r\nEND:VCARD\r\n\
BEGIN:VCARD\r\nVERSION:3.0\r\nEND:VCARD\r\n";

    #[test]
    fn a_history_card_may_have_no_name_and_a_bare_type() {
        let calls = parse_calls(CALLS, 50);
        assert_eq!(calls.len(), 3, "a card that says nothing is no call");
        assert_eq!((calls[0].kind, &calls[0].name), (CallKind::Missed, &None));
        assert_eq!(calls[0].number.as_deref(), Some("+15550102030"));
        assert_eq!(calls[1].kind, CallKind::Outgoing);
        assert_eq!(calls[1].name.as_deref(), Some("Ana Lopez"));
        // The two are six seconds apart, over midnight.
        let at = |i: usize| calls[i].at_clock_ms.unwrap();
        assert_eq!(at(0) - at(1), 6_000);
        assert!(!calls[0].at_utc && calls[2].at_utc);
        // A number is no name, and one that was withheld is none.
        let third = (calls[2].kind, &calls[2].name, &calls[2].number);
        assert_eq!(third, (CallKind::Incoming, &None, &None));
        assert_eq!(parse_calls(CALLS, 2).len(), 2);
    }

    #[test]
    fn the_time_of_a_call_is_counted_on_its_own_clock() {
        for (text, seconds) in [
            ("19700101T000000", 0),
            ("20000229T000000", 951_782_400),
            ("20261007T111657", 1_791_371_817),
            ("2026-10-07T11:16:57", 1_791_371_817),
        ] {
            assert_eq!(clock_ms(text), Some((seconds * 1_000, false)), "{text}");
        }
        for bad in [
            "",
            "T",
            "20261007",
            "20261307T000000",
            "20260229T000000",
            "2026100\u{e9}T0000",
        ] {
            assert_eq!(clock_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn falls_back_to_structured_name_then_number() {
        let text = "BEGIN:VCARD\nN:Lopez;Ana;M.;Dr.;\nTEL:123\nEND:VCARD\n\
BEGIN:VCARD\nTEL;WORK:987\nEND:VCARD\n";
        let cards = parse_vcards(text);
        assert_eq!(cards[0].name, "Dr. Ana M. Lopez");
        assert_eq!(cards[0].numbers[0].label, "");
        assert_eq!(cards[1].name, "987");
        assert_eq!(cards[1].numbers[0].label, "work");
    }

    #[test]
    fn card_without_name_or_number_is_dropped() {
        assert!(parse_vcards("BEGIN:VCARD\nEMAIL:a@b\nEND:VCARD\n").is_empty());
    }

    #[test]
    fn unfolds_continuation_lines() {
        let text = "BEGIN:VCARD\nFN:Very Long\n  Name\nTEL:1\nEND:VCARD\n";
        // The fold's one leading space is removed; the second space is content.
        assert_eq!(parse_vcards(text)[0].name, "Very Long Name");
    }

    #[test]
    fn decodes_quoted_printable_names() {
        let text = "BEGIN:VCARD\nFN;ENCODING=QUOTED-PRINTABLE:Jos=C3=A9\nTEL:5\nEND:VCARD\n";
        assert_eq!(parse_vcards(text)[0].name, "Jos\u{e9}");
    }

    #[test]
    fn quoted_printable_soft_break_joins_lines() {
        let text = "BEGIN:VCARD\nFN;ENCODING=QUOTED-PRINTABLE:Jo=\n=C3=A9\nTEL:5\nEND:VCARD\n";
        assert_eq!(parse_vcards(text)[0].name, "Jo\u{e9}");
    }

    #[test]
    fn resolves_escapes() {
        let text = "BEGIN:VCARD\nFN:Smith\\, Jo\\;hn\nTEL:1\nEND:VCARD\n";
        assert_eq!(parse_vcards(text)[0].name, "Smith, Jo;hn");
    }

    #[test]
    fn vcard_21_bare_type_tokens() {
        let text = "BEGIN:VCARD\nFN:Bo\nTEL;CELL;VOICE:111\nTEL;HOME:222\nEND:VCARD\n";
        let c = &parse_vcards(text)[0];
        assert_eq!(c.numbers[0].label, "mobile");
        assert_eq!(c.numbers[1].label, "home");
    }

    #[test]
    fn tolerates_garbage_and_truncation() {
        assert!(parse_vcards("").is_empty());
        assert!(parse_vcards("not a vcard at all \u{0}\u{1}").is_empty());
        // A card cut off before END is never emitted.
        assert!(parse_vcards("BEGIN:VCARD\nFN:Half\nTEL:1\n").is_empty());
        // Lines without a colon are skipped.
        assert_eq!(parse_vcards("BEGIN:VCARD\nJUNK\nFN:Ok\nEND:VCARD").len(), 1);
    }

    #[test]
    fn caps_the_number_of_contacts() {
        let mut text = String::new();
        for i in 0..(MAX_CONTACTS + 10) {
            text.push_str(&format!("BEGIN:VCARD\nFN:C{i}\nTEL:{i}\nEND:VCARD\n"));
        }
        assert_eq!(parse_vcards(&text).len(), MAX_CONTACTS);
    }

    #[test]
    fn oversized_input_is_cut_on_a_char_boundary() {
        let filler = "é".repeat(MAX_VCARD_BYTES / 2 + 10);
        let text = format!("BEGIN:VCARD\nFN:Ok\nNOTE:{filler}\nEND:VCARD\n");
        // Must not panic; the cut payload is still parsed without the END.
        let _ = parse_vcards(&text);
    }

    #[test]
    fn caps_numbers_per_contact() {
        let mut text = String::from("BEGIN:VCARD\nFN:Many\n");
        for i in 0..20 {
            text.push_str(&format!("TEL:{i}\n"));
        }
        text.push_str("END:VCARD\n");
        assert_eq!(parse_vcards(&text)[0].numbers.len(), MAX_NUMBERS);
    }
}
