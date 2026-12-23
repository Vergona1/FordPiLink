//! PBAP vCard parsing (vCard 2.1 and 3.0 as the phone sends them).
//!
//! Only the fields the car needs are read: `FN`, `N`, `TEL` (with its type
//! label) and the first `ADR`. Everything else is skipped. The parser is
//! tolerant: a malformed property is dropped, never the whole phone book, and
//! the input size and contact count are capped so a misbehaving phone cannot
//! grow memory without bound.

use carlink_core::{Contact, PhoneNumber};

/// Largest phone-book payload accepted, bytes.
pub const MAX_VCARD_BYTES: usize = 8 * 1024 * 1024;
/// Most contacts kept from one payload.
pub const MAX_CONTACTS: usize = 5_000;
/// Most numbers kept per contact.
const MAX_NUMBERS: usize = 8;

/// Parses a payload with any number of vCards. Returns at most
/// [`MAX_CONTACTS`] contacts, in file order.
pub fn parse_vcards(text: &str) -> Vec<Contact> {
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
                if let Some(done) = card.take().and_then(Card::finish) {
                    out.push(done);
                    if out.len() >= MAX_CONTACTS {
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
