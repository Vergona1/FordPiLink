//! Reading a damaged configuration file: what is good counts, the rest is the
//! default.

use std::path::Path;

use toml::{Table, Value};

use super::Config;
use crate::error::CoreError;

impl Config {
    /// The configuration in `path` with defaults for everything that is broken
    /// there, and one line for each such part. The lines name keys and line
    /// numbers; they never quote the file.
    pub fn load_forgiving(path: &Path) -> (Self, Vec<String>) {
        match std::fs::read(path) {
            Ok(bytes) => Self::from_damaged(&String::from_utf8_lossy(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Self::default(), Vec::new()),
            Err(e) => (
                Self::default(),
                vec![format!("{} cannot be read: {e}", path.display())],
            ),
        }
    }

    fn from_damaged(text: &str) -> (Self, Vec<String>) {
        if let Ok(config) = Self::from_toml_str(text) {
            return (config, Vec::new());
        }
        let mut problems = Vec::new();
        let given = readable_sections(text, &mut problems);
        let mut good = Table::new();
        for (path, value) in leaves(&given) {
            let before = good.clone();
            insert(&mut good, &path, value);
            if good.clone().try_into::<Self>().is_err() {
                good = before;
                problems.push(format!("{} has a wrong value", path.join(".")));
            }
        }
        loop {
            let (config, issues) = judge(&good);
            if issues.is_empty() {
                return (config, problems);
            }
            // The key whose absence helps. A check of two keys together is
            // settled by dropping either.
            let better = leaves(&good).into_iter().find_map(|(path, _)| {
                let mut without = good.clone();
                remove(&mut without, &path);
                let left = judge(&without).1;
                (left.len() < issues.len()).then_some((without, left))
            });
            let Some((without, left)) = better else {
                problems.extend(issues);
                problems.push("nothing of the file can be used".to_owned());
                return (Self::default(), problems);
            };
            problems.extend(issues.into_iter().filter(|issue| !left.contains(issue)));
            good = without;
        }
    }
}

/// The configuration of `table` and what the checks say about it.
fn judge(table: &Table) -> (Config, Vec<String>) {
    let Ok(config) = table.clone().try_into::<Config>() else {
        return (Config::default(), vec!["a value has a wrong type".into()]);
    };
    let issues = match config.validate() {
        Ok(()) => Vec::new(),
        Err(CoreError::ConfigInvalid(issues)) => issues,
        Err(e) => vec![e.to_string()],
    };
    (config, issues)
}

/// The tables of `text`, without every `[section]` that is not valid TOML. A
/// section is dropped as a whole: keys behind a broken header would otherwise
/// land in the section before it.
fn readable_sections(text: &str, problems: &mut Vec<String>) -> Table {
    let mut sections: Vec<(usize, String)> = vec![(1, String::new())];
    for (n, line) in text.lines().enumerate() {
        if line.trim_start().starts_with('[') {
            sections.push((n + 1, String::new()));
        }
        if let Some((_, section)) = sections.last_mut() {
            section.push_str(line);
            section.push('\n');
        }
    }
    let mut kept = String::new();
    let mut table = Table::new();
    for (line, section) in sections {
        let longer = format!("{kept}{section}");
        match longer.parse::<Table>() {
            Ok(parsed) => (kept, table) = (longer, parsed),
            Err(_) => problems.push(format!("the section at line {line} is not valid TOML")),
        }
    }
    table
}

/// Every value that is not a table, with its path.
fn leaves(table: &Table) -> Vec<(Vec<String>, Value)> {
    let mut out = Vec::new();
    for (key, value) in table {
        if let Value::Table(inner) = value {
            for (mut path, value) in leaves(inner) {
                path.insert(0, key.clone());
                out.push((path, value));
            }
        } else {
            out.push((vec![key.clone()], value.clone()));
        }
    }
    out
}

fn insert(table: &mut Table, path: &[String], value: Value) {
    match path {
        [] => {}
        [key] => {
            table.insert(key.clone(), value);
        }
        [key, rest @ ..] => {
            let inner = table
                .entry(key.clone())
                .or_insert_with(|| Value::Table(Table::new()));
            if let Value::Table(inner) = inner {
                insert(inner, rest, value);
            }
        }
    }
}

fn remove(table: &mut Table, path: &[String]) {
    match path {
        [] => {}
        [key] => {
            table.remove(key);
        }
        [key, rest @ ..] => {
            if let Some(Value::Table(inner)) = table.get_mut(key) {
                remove(inner, rest);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "[general]\nlog_level = \"debug\"\n";

    #[test]
    fn a_good_file_gives_no_problem() {
        let (config, problems) = Config::from_damaged(GOOD);
        assert_eq!(config, Config::from_toml_str(GOOD).unwrap());
        assert!(problems.is_empty());
    }

    #[test]
    fn the_reference_file_cut_anywhere_still_loads() {
        let text = Config::default().to_reference_file().unwrap();
        for (n, _) in text.char_indices().step_by(997) {
            let (config, _) = Config::from_damaged(&text[..n]);
            assert!(config.validate().is_ok(), "cut at {n}");
        }
    }

    #[test]
    fn a_broken_section_is_dropped_and_the_others_count() {
        let text = format!("{GOOD}[usb\nenabled = false\n[http]\nport = 9000\n[iap2]\ndevice_na");
        let (config, problems) = Config::from_damaged(&text);
        assert_eq!(config.general.log_level, "debug");
        assert_eq!(config.http.port, 9000);
        assert!(config.usb.enabled);
        assert_eq!(problems.len(), 2, "{problems:?}");
    }

    #[test]
    fn a_wrong_type_and_a_value_that_cannot_work_cost_one_key_each() {
        let text = format!(
            "{GOOD}[http]\nport = \"private\"\nenabled = false\n\
             [iap2]\nadvertised_window = 0\n[carplay.video]\nforce_width = 800\n"
        );
        let (config, problems) = Config::from_damaged(&text);
        assert_eq!(config.general.log_level, "debug");
        assert!(!config.http.enabled);
        assert_eq!(config.http.port, Config::default().http.port);
        assert_eq!(config.carplay.video.force_width, None);
        assert!(config.iap2.advertised_window >= 1);
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(!problems.join(" ").contains("private"));
    }

    #[test]
    fn anything_in_place_of_the_file_gives_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("carlink.toml");
        assert_eq!(Config::load_forgiving(&path), (Config::default(), vec![]));
        for junk in [&b""[..], &[0_u8; 4096], &[0xff, 0xfe, 0x5b, 0x0a]] {
            std::fs::write(&path, junk).unwrap();
            assert_eq!(Config::load_forgiving(&path).0, Config::default());
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let (config, problems) = Config::load_forgiving(&path);
        assert_eq!((config, problems.len()), (Config::default(), 1));
        assert!(Config::load(&path).is_err(), "the check stays strict");
    }
}
