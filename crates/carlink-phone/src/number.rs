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

/// Cleans a user-typed number and checks it can be dialled.
///
/// Spaces, hyphens, dots and brackets are removed; letters are upper-cased.
/// Accepts `0-9 + * # , A-D` only.
pub fn dial_string(input: &str) -> Result<String, PhoneError> {
    let cleaned: String = input
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '.' | '(' | ')' | '\t'))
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
    if let Some(bad) = cleaned.chars().find(|c| !is_dial_char(*c)) {
        return Err(PhoneError::InvalidNumber(format!(
            "character {bad:?} cannot be dialled"
        )));
    }
    Ok(cleaned)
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
        assert!(dial_string("12;DROP").is_err());
        assert!(dial_string("1".repeat(81).as_str()).is_err());
        assert!(dial_string("1".repeat(80).as_str()).is_ok());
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
