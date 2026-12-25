//! Telephone number handling: dial-string validation and matching.
//!
//! HFP and the telephony D-Bus services speak in dial strings (`0-9 + * # , A-D`,
//! 1 to 80 characters). Phone book entries are free text ("(555) 010-2030"),
//! so matching compares the digits only, using the last ten of them to cope
//! with country prefixes.

use crate::error::PhoneError;

/// Longest dial string accepted by the telephony services.
pub const MAX_DIAL_LEN: usize = 80;

/// Number of trailing digits used to match two numbers.
const MATCH_DIGITS: usize = 10;

/// Cleans a number that was typed or comes from the phone, and checks it can be
/// dialled.
///
/// Spaces, dashes, dots, slashes and brackets are removed. A `,` stays: it is a pause.
/// What follows a `;` (the phone waits there) or the word for an extension is not
/// dialled. Any other sign is refused, never left out: the rest would be another
/// number. `A-D` are tones, so they only follow a pause.
pub fn dial_string(input: &str) -> Result<String, PhoneError> {
    let cleaned: String = without_extension(input)?
        .chars()
        .filter(|c| !is_filler(*c))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if cleaned.is_empty() {
        return Err(PhoneError::InvalidNumber("empty number".into()));
    }
    if cleaned.chars().count() > MAX_DIAL_LEN {
        return Err(PhoneError::InvalidNumber(format!(
            "longer than {MAX_DIAL_LEN} characters"
        )));
    }
    let mut paused = false;
    for c in cleaned.chars() {
        paused |= c == ',';
        if !is_dial_char(c) || (c.is_ascii_alphabetic() && !paused) {
            return Err(cannot_dial(c));
        }
    }
    Ok(cleaned)
}

fn cannot_dial(bad: char) -> PhoneError {
    PhoneError::InvalidNumber(format!("character {bad:?} cannot be dialled"))
}

/// Signs that only make a number easier to read. The iPhone also sends dashes and
/// spaces that do not break, and marks for the direction of the text.
fn is_filler(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '-' | '.'
                | '('
                | ')'
                | '/'
                | '\u{2010}'..='\u{2015}'
                | '\u{2212}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}'
        )
}

/// The part of a number before `;` or before `x`, `ext` and the like. Only when a
/// number follows that: `12;DROP` and `800-X` are no numbers with an extension.
fn without_extension(input: &str) -> Result<&str, PhoneError> {
    let input = match input.split_once(';') {
        None => input,
        Some((number, rest)) => {
            let odd = |c: &char| !is_dial_char(*c) && !is_filler(*c) && *c != ';';
            if let Some(bad) = rest.chars().find(odd) {
                return Err(cannot_dial(bad));
            }
            number
        }
    };
    let Some(at) = input.find(|c: char| c.is_ascii_alphabetic()) else {
        return Ok(input);
    };
    let (number, rest) = input.split_at(at);
    let end = rest.find(|c: char| !c.is_ascii_alphabetic());
    let (word, extension) = rest.split_at(end.unwrap_or(rest.len()));
    let known = ["x", "ext", "extn", "extension"];
    let is_extension = known.iter().any(|k| word.eq_ignore_ascii_case(k))
        && has_digit(number)
        && has_digit(extension)
        && !extension.contains(char::is_alphabetic);
    Ok(if is_extension { number } else { input })
}

fn has_digit(text: &str) -> bool {
    text.contains(|c: char| c.is_ascii_digit())
}

/// Checks a DTMF digit string (sent during a call); at most 32 digits.
pub fn dtmf_string(input: &str) -> Result<String, PhoneError> {
    let cleaned: String = input.chars().map(|c| c.to_ascii_uppercase()).collect();
    if cleaned.is_empty() || cleaned.chars().count() > 32 {
        return Err(PhoneError::InvalidNumber(
            "DTMF string must be 1 to 32 characters".into(),
        ));
    }
    if let Some(bad) = cleaned.chars().find(|c| !is_dial_char(*c) || *c == ',') {
        return Err(PhoneError::InvalidNumber(format!(
            "DTMF character {bad:?} is not a tone"
        )));
    }
    Ok(cleaned)
}

const fn is_dial_char(c: char) -> bool {
    matches!(c, '0'..='9' | '+' | '*' | '#' | ',' | 'A'..='D')
}

/// Digits only, in order.
pub fn digits(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

/// The key used to compare two numbers: their last ten digits.
///
/// Returns `None` when the text has no digits (names, empty fields), so such
/// values never match each other.
pub fn match_key(text: &str) -> Option<String> {
    let d = digits(text);
    if d.is_empty() {
        return None;
    }
    let start = d.len().saturating_sub(MATCH_DIGITS);
    Some(d[start..].to_owned())
}

/// `true` when both texts name the same number.
pub fn same_number(a: &str, b: &str) -> bool {
    match (match_key(a), match_key(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dial_string_cleans_and_validates() {
        assert_eq!(dial_string("(555) 010-2030").unwrap(), "5550102030");
        assert_eq!(dial_string("+1 555.010.2030").unwrap(), "+15550102030");
        assert_eq!(dial_string("*21#").unwrap(), "*21#");
        assert_eq!(dial_string("1,2a").unwrap(), "1,2A");
    }

    #[test]
    fn dial_string_rejects_bad_input() {
        assert!(dial_string("").is_err());
        assert!(dial_string("  -  ").is_err());
        assert!(dial_string("555x").is_err());
        assert!(dial_string("555 x20 y3").is_err());
        assert!(dial_string("1-800-EXAMPLE").is_err());
        assert!(
            dial_string("1-800-CAB").is_err(),
            "no tones without a pause"
        );
        assert!(dial_string("555\u{2022}0100").is_err());
        assert!(dial_string("12;DROP").is_err());
        assert!(dial_string("1".repeat(81).as_str()).is_err());
        assert!(dial_string("1".repeat(80).as_str()).is_ok());
    }

    #[test]
    fn a_pause_is_dialled_and_an_extension_is_not() {
        for (number, dialled) in [
            ("+1 512 555 0100,204", "+15125550100,204"),
            ("+1 512 555 0100,,2;204#", "+15125550100,,2"),
            ("+1 512 555 0100;204", "+15125550100"),
            ("(512) 555-0100 x204", "5125550100"),
            ("(512) 555-0100 ext. 204", "5125550100"),
            ("512 555 0100 Extension 204", "5125550100"),
            // As the iPhone writes numbers.
            (
                "\u{202a}+1\u{a0}(512)\u{a0}555\u{2011}0100\u{202c}",
                "+15125550100",
            ),
        ] {
            assert_eq!(dial_string(number).unwrap(), dialled, "{number}");
        }
    }

    #[test]
    fn dtmf_rejects_comma_and_empty() {
        assert_eq!(dtmf_string("1#*").unwrap(), "1#*");
        assert!(dtmf_string("").is_err());
        assert!(dtmf_string("1,2").is_err());
        assert!(dtmf_string(&"1".repeat(33)).is_err());
    }

    #[test]
    fn numbers_match_on_last_ten_digits() {
        assert!(same_number("+1 (555) 010-2030", "5550102030"));
        assert!(same_number("15550102030", "555-010-2030"));
        assert!(!same_number("5550102031", "5550102030"));
        assert!(!same_number("Mom", "Mom"));
        assert_eq!(match_key("abc"), None);
        assert_eq!(match_key("12"), Some("12".into()));
    }
}
