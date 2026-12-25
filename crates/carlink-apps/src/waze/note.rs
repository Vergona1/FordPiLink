//! What an unknown screen of Waze is made of, for correcting the labels.
//!
//! The file holds resource names, classes and flags. Of the texts it holds
//! only those that are a label of the table; for others it says that there is
//! one. So it has no addresses, names or places in it.

use std::collections::HashMap;
use std::fmt::Write;

use super::labels::{El, fold};
use super::view::View;

/// Most elements in the file.
const MAX_NODES: usize = 400;

/// Longest name, characters.
const MAX_NAME: usize = 60;

pub(super) fn describe(step: &str, view: &View) -> String {
    let nodes = view.nodes();
    let mut out = String::new();
    // Writing to a String does not fail.
    let _ = writeln!(out, "step {step}");
    let _ = writeln!(out, "place {}", view.place().name());
    let _ = writeln!(out, "elements {}", nodes.len());
    let mut depths: HashMap<u32, usize> = HashMap::new();
    for node in nodes.iter().take(MAX_NODES) {
        let above = node.parent.and_then(|p| depths.get(&p));
        let depth = above.map_or(0, |d| d + 1);
        depths.insert(node.id, depth);
        let _ = write!(
            out,
            "{:width$}{}",
            "",
            name(&node.class),
            width = depth.min(40)
        );
        if !node.res.is_empty() {
            let _ = write!(out, " res={}", name(&node.res));
        }
        for (key, text) in [("text", &node.text), ("desc", &node.desc)] {
            if !text.is_empty() {
                let label = known(view, text).unwrap_or("(other)");
                let _ = write!(out, " {key}={label}");
            }
        }
        let flags = [
            (node.clickable, "clickable"),
            (!node.enabled, "disabled"),
            (node.checked, "checked"),
            (node.editable, "editable"),
            (node.scrollable, "scrollable"),
        ];
        for (_, flag) in flags.iter().filter(|f| f.0) {
            let _ = write!(out, " {flag}");
        }
        out.push('\n');
    }
    out
}

/// The label of the table that equals the text.
fn known<'a>(view: &'a View, text: &str) -> Option<&'a str> {
    let text = fold(text);
    let labels = El::ALL.iter().map(|el| view.labels().get(*el));
    let mut all = labels.flat_map(|l| l.text.iter().chain(&l.desc));
    all.find(|l| **l == text).map(String::as_str)
}

/// A name out of the app's code. Anything else could be content.
fn name(name: &str) -> &str {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_.$".contains(c);
    let starts = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
    if starts && name.len() <= MAX_NAME && name.chars().all(plain) {
        name
    } else {
        "?"
    }
}
