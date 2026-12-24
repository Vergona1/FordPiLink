//! The text field that has the focus on a page of a browser window.
//!
//! The car's screen has no keyboard, so the shell draws one and the text is
//! handed to the page here: for the YouTube site and for the sign-in window.

use std::time::Duration;

use carlink_core::TextField;
use serde_json::{Value, json};

use crate::cdp::{CdpError, CdpSocket};

/// Defines `field()`, the focused element when it takes typed text, else null,
/// and `report()`, what the shell may know about it.
const FIELD_FN_JS: &str = r#"
  const field = () => {
    let e = document.activeElement;
    while (e && e.shadowRoot && e.shadowRoot.activeElement) { e = e.shadowRoot.activeElement; }
    if (!e) { return null; }
    if (e.tagName === 'INPUT') {
      const typed = ['text', 'search', 'email', 'password', 'tel', 'url', 'number'].includes(e.type);
      return typed && !e.readOnly && !e.disabled ? e : null;
    }
    if (e.tagName === 'TEXTAREA') { return !e.readOnly && !e.disabled ? e : null; }
    return e.isContentEditable ? e : null;
  };
  const report = () => {
    const e = field();
    if (!e) { return null; }
    const secret = e.type === 'password';
    return { secret, text: secret ? '' : String(e.value ?? e.textContent ?? '').slice(0, 500) };
  };
"#;

/// Selects the text of field `e`, so that typing replaces it. Answers `"line"`
/// or `"area"` (Enter makes a new line there).
const SELECT_JS: &str = r#"
  if (e.select) { e.select(); } else { document.execCommand('selectAll'); }
  return e.tagName === 'INPUT' ? 'line' : 'area';
"#;

/// `true` when the form around the field has another visible field that is
/// still empty: Enter would send a user name without its password.
const UNFINISHED_JS: &str = r#"
  const e = field();
  return !!(e && e.form) && [...e.form.elements].some(o =>
    o !== e && o.tagName === 'INPUT' && ['text', 'email', 'password', 'tel'].includes(o.type)
    && !o.value && !o.disabled && !o.readOnly && o.tabIndex >= 0
    && o.getClientRects().length > 0 && getComputedStyle(o).visibility === 'visible');
"#;

const LEAVE_JS: &str = "const e = field(); if (e) { e.blur(); } return true;";

/// A script that may use `field()` and `report()`.
pub(crate) fn with_field(body: &str) -> String {
    format!("(() => {{{FIELD_FN_JS}{body}}})()")
}

/// What happens after the text is in the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum After {
    /// Enter, except in a field with several lines.
    Submit,
    /// The same, but not while the form has an empty field left.
    SubmitWhenComplete,
}

/// The focused field; the text of a password field is never read.
pub(crate) async fn focused(
    page: &mut CdpSocket,
    budget: Duration,
) -> Result<Option<TextField>, CdpError> {
    let found = page
        .evaluate(&with_field("return report();"), budget)
        .await?;
    // `TextField` fills in what is missing, so ask for the object first.
    Ok(found
        .is_object()
        .then(|| serde_json::from_value(found).ok())
        .flatten())
}

/// Replaces the text of the focused field, or of the element `otherwise` (a
/// script expression) finds when none has the focus. `false`: there is no field.
pub(crate) async fn type_text(
    page: &mut CdpSocket,
    text: &str,
    otherwise: Option<&str>,
    after: After,
    budget: Duration,
) -> Result<bool, CdpError> {
    let other = otherwise.unwrap_or("null");
    let select = format!(
        "let e = field();
         if (!e) {{
           e = {other};
           if (e) {{ e.focus(); }}
           if (!e || document.activeElement !== e) {{ return null; }}
         }}{SELECT_JS}"
    );
    let kind = page.evaluate(&with_field(&select), budget).await?;
    let Some(kind) = kind.as_str() else {
        return Ok(false);
    };
    // Typed by the browser, not by a script: the text is never part of a
    // script, and the page sees ordinary input.
    page.call("Input.insertText", json!({"text": text}), budget)
        .await?;
    let submit = kind == "line"
        && (after == After::Submit
            || page.evaluate(&with_field(UNFINISHED_JS), budget).await? != Value::Bool(true));
    if submit {
        for step in ["keyDown", "keyUp"] {
            let mut key = json!({
                "type": step, "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13
            });
            if step == "keyDown" {
                key["text"] = "\r".into();
            }
            page.call("Input.dispatchKeyEvent", key, budget).await?;
        }
    }
    // The page may be loading already; the text has been typed either way.
    let _ = leave(page, budget).await;
    Ok(true)
}

/// Takes the focus off the field, so the next tap on it is noticed.
pub(crate) async fn leave(page: &mut CdpSocket, budget: Duration) -> Result<(), CdpError> {
    page.evaluate(&with_field(LEAVE_JS), budget).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_never_leaves_the_page() {
        assert!(with_field("").contains("text: secret ? '' :"));
    }
}
