//! The text field that has the focus on a page of a browser window.
//!
//! The car's screen has no keyboard, so the shell draws one and the text is
//! handed to the page here: for the YouTube site, the sign-in window and the Starlink
//! account.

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
  // A "show password" button turns a password field into a text field, so every
  // password field is remembered while it still is one.
  const secretive = e => {
    if (e.type === 'password') { e.__carlinkSecret = true; }
    // The code of a sign-in and what is on a card are no words to dictate either.
    return e.__carlinkSecret === true || e.maxLength === 1
      || /^(one-time-code|cc-)/i.test(e.getAttribute('autocomplete') ?? '')
      || ['autocomplete', 'name', 'id'].some(a =>
        /pass|pwd|\botp\b|one.?time|verif\w*.?code|card.?num|cvc|cvv/i.test(e.getAttribute(a) ?? ''));
  };
  const report = () => {
    document.querySelectorAll('input[type=password]').forEach(secretive);
    const e = field();
    if (!e) { return null; }
    const secret = secretive(e);
    return { secret, text: secret ? '' : String(e.value ?? e.textContent ?? '').slice(0, 500) };
  };
"#;

/// Defines `boxes()` for a script that has `field()`.
const BOXES_JS: &str = r#"
  // The boxes of a code: one letter each, and the whole code is typed at once.
  const boxes = () => {
    const at = field();
    if (at && at.maxLength !== 1) { return []; }
    return [...(at ? at.getRootNode() : document).querySelectorAll('input')].filter(i =>
      i.maxLength === 1 && (!at || i.form === at.form) && !i.readOnly && !i.disabled
      && i.getClientRects().length > 0);
  };
"#;

/// Selects the text of field `e`, so that typing replaces it. Answers `"line"`
/// or `"area"` (Enter makes a new line there).
const SELECT_JS: &str = r#"
  if (e.select) { e.select(); } else { document.execCommand('selectAll'); }
  return e.tagName === 'INPUT' ? 'line' : 'area';
"#;

/// `true` when the form around the field (or the page, for fields outside any
/// form) has another visible field that is still empty: Enter would send a user
/// name without its password.
const UNFINISHED_JS: &str = r#"
  const e = field();
  return !!e && [...e.getRootNode().querySelectorAll('input')].some(o =>
    o !== e && o.form === e.form
    && ['text', 'email', 'password', 'tel', 'number'].includes(o.type)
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
    reported(page, "return report();", budget).await
}

/// What a script that may use `field()` and `report()` says about a field.
pub(crate) async fn reported(
    page: &mut CdpSocket,
    script: &str,
    budget: Duration,
) -> Result<Option<TextField>, CdpError> {
    let found = page.evaluate(&with_field(script), budget).await?;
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
    if type_code(page, text, budget).await? {
        return Ok(true);
    }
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

/// Types a code into its boxes, one letter into each from the first one on. A page that
/// goes on to the next box by itself ends at the same one. Nothing is sent off: many of
/// these pages do it after the last letter, and a code sent twice is refused. `false`:
/// the focus is not in such a box, or there is no more than one.
async fn type_code(page: &mut CdpSocket, text: &str, budget: Duration) -> Result<bool, CdpError> {
    let letters: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    if letters.len() < 2 {
        return Ok(false);
    }
    let count = format!("{BOXES_JS} return field() ? boxes().length : 0;");
    let count = page.evaluate(&with_field(&count), budget).await?;
    let count = count.as_u64().unwrap_or(0) as usize;
    if count < 2 {
        return Ok(false);
    }
    for (n, letter) in letters.into_iter().take(count).enumerate() {
        let next = format!(
            "{BOXES_JS} const box = boxes()[{n}]; if (!box) {{ return false; }}
             box.focus(); box.select(); return true;"
        );
        if page.evaluate(&with_field(&next), budget).await? != Value::Bool(true) {
            break;
        }
        let letter = json!({"text": letter.to_string()});
        page.call("Input.insertText", letter, budget).await?;
    }
    // The page may be loading already.
    let _ = leave(page, budget).await;
    Ok(true)
}

/// Takes the focus off the field, so the next tap on it is noticed.
pub(crate) async fn leave(page: &mut CdpSocket, budget: Duration) -> Result<(), CdpError> {
    page.evaluate(&with_field(LEAVE_JS), budget).await?;
    Ok(())
}

/// Types into the frame inside the page that has the focus, such as the number of a card
/// in the form of a payment. Nobody here can look into it, so nothing is known of the
/// field and nothing is sent off. `false`: no frame has the focus.
pub(crate) async fn type_into_frame(
    page: &mut CdpSocket,
    text: &str,
    budget: Duration,
) -> Result<bool, CdpError> {
    let framed = "document.activeElement !== null && document.activeElement.tagName === 'IFRAME'";
    if page.evaluate(framed, budget).await? != Value::Bool(true) {
        return Ok(false);
    }
    // The browser hands both to the frame. What stands there is replaced.
    for step in ["rawKeyDown", "keyUp"] {
        let mut key = json!({
            "type": step, "key": "a", "code": "KeyA", "windowsVirtualKeyCode": 65, "modifiers": 2
        });
        if step == "rawKeyDown" {
            key["commands"] = json!(["selectAll"]);
        }
        page.call("Input.dispatchKeyEvent", key, budget).await?;
    }
    page.call("Input.insertText", json!({"text": text}), budget)
        .await?;
    leave_frame(page, budget).await?;
    Ok(true)
}

/// Takes the focus off a frame inside the page.
pub(crate) async fn leave_frame(page: &mut CdpSocket, budget: Duration) -> Result<(), CdpError> {
    let leave = "(() => { const e = document.activeElement;
        if (e && e.tagName === 'IFRAME') { e.blur(); } return true; })()";
    page.evaluate(leave, budget).await.map(drop)
}

/// Makes a page draw everything larger or smaller.
pub(crate) fn zoom_script(percent: u16) -> String {
    let zoom = f32::from(percent) / 100.0;
    format!("(() => {{ document.documentElement.style.zoom = '{zoom}'; return true; }})()")
}

/// Runs [`zoom_script`] on a page.
pub(crate) async fn zoom(
    page: &mut CdpSocket,
    percent: u16,
    budget: Duration,
) -> Result<(), CdpError> {
    page.evaluate(&zoom_script(percent), budget).await.map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_never_leaves_the_page() {
        assert!(with_field("").contains("text: secret ? '' :"));
    }

    /// A page for Node.js: `inputs` are its fields, the first has the focus.
    const PAGE_JS: &str = r#"
      const input = (type, attrs = {}, more = {}) => ({
        tagName: 'INPUT', type, value: '', form: null, tabIndex: 0,
        getAttribute: a => attrs[a] ?? null, getRootNode: () => document,
        getClientRects: () => [1], ...more });
      let inputs = [];
      const document = {
        get activeElement() { return inputs[0]; },
        querySelectorAll: q => inputs.filter(i => q === 'input' || i.type === 'password') };
      const getComputedStyle = () => ({ visibility: 'visible' });
      const same = (what, got, want) => {
        if (JSON.stringify(got) !== JSON.stringify(want)) {
          console.error(what, got); process.exitCode = 1;
        }
      };
    "#;

    /// Runs the page scripts for real where Node.js is installed.
    fn check_in_node(checks: &str) {
        let script = format!("{PAGE_JS}{checks}");
        match std::process::Command::new("node")
            .args(["-e", &script])
            .output()
        {
            Ok(out) => assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            ),
            Err(_) => eprintln!("skipped: Node.js is not installed"),
        }
    }

    #[test]
    fn a_password_made_visible_stays_secret() {
        let report = with_field("return report();");
        check_in_node(&format!(
            r#"
            const report = () => {report};
            const hidden = {{ secret: true, text: '' }};
            // Seen as a password field before it has the focus, then shown.
            const box = input('password', {{}}, {{ value: 'hunter2' }});
            inputs = [input('text', {{ name: 'user' }}, {{ value: 'me' }}), box];
            same('user name', report(), {{ secret: false, text: 'me' }});
            box.type = 'text';
            inputs = [box];
            same('shown', report(), hidden);
            // Shown before it was ever looked at.
            for (const attrs of [{{ autocomplete: 'current-password' }}, {{ name: 'Passwd' }},
                                 {{ id: 'login-password' }}, {{ autocomplete: 'one-time-code' }},
                                 {{ autocomplete: 'cc-number' }}, {{ name: 'verificationCode' }},
                                 {{ id: 'otp' }}, {{ name: 'cvc' }}]) {{
              inputs = [input('text', attrs, {{ value: 'hunter2' }})];
              same('by name', report(), hidden);
            }}
            for (const attrs of [{{ name: 'zipCode' }}, {{ autocomplete: 'email' }}]) {{
              inputs = [input('text', attrs, {{ value: 'x' }})];
              same('no secret', report(), {{ secret: false, text: 'x' }});
            }}
            inputs = [input('text', {{}}, {{ value: '7', maxLength: 1 }})];
            same('box of a code', report(), hidden);
            "#
        ));
    }

    #[tokio::test]
    async fn a_code_is_spread_over_its_boxes() {
        let browser = crate::testkit::FakeBrowser::start(Box::new(|method, params| {
            let script = params["expression"].as_str().unwrap_or_default();
            let value = if script.contains("boxes().length") {
                json!(6)
            } else {
                json!(true)
            };
            match method {
                "Runtime.evaluate" => json!({"result": {"value": value}}),
                _ => json!({}),
            }
        }))
        .await;
        let budget = Duration::from_secs(5);
        let body = crate::cdp::http_get(browser.port(), "/json/list", budget)
            .await
            .unwrap();
        let page = crate::cdp::pick_page(&crate::cdp::parse_targets(&body), |_| true).unwrap();
        let mut page = CdpSocket::connect(&page).await.unwrap();
        let after = After::SubmitWhenComplete;
        assert!(
            type_text(&mut page, "123 456", None, after, budget)
                .await
                .unwrap()
        );
        let calls = browser.calls();
        let typed: Vec<_> = calls
            .iter()
            .filter(|(m, _)| m == "Input.insertText")
            .map(|(_, p)| p["text"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(typed, ["1", "2", "3", "4", "5", "6"]);
        assert!(!calls.iter().any(|(_, p)| p["key"] == "Enter"));
    }

    #[test]
    fn enter_waits_for_every_visible_field() {
        let unfinished = with_field(UNFINISHED_JS);
        check_in_node(&format!(
            r#"
            const unfinished = () => {unfinished};
            const user = input('email', {{}}, {{ value: 'me' }});
            inputs = [user, input('password')];
            same('no form', unfinished(), true);
            inputs = [user, input('password', {{}}, {{ value: 'x' }})];
            same('all filled', unfinished(), false);
            inputs = [user, input('password', {{}}, {{ tabIndex: -1 }})];
            same('decoy', unfinished(), false);
            const form = {{}};
            inputs = [input('number', {{}}, {{ form, value: '1' }}), input('number', {{}}, {{ form }})];
            same('code boxes', unfinished(), true);
            inputs = [input('text', {{}}, {{ form, value: '1' }}), input('text')];
            same('field of another form', unfinished(), false);
            "#
        ));
    }
}
