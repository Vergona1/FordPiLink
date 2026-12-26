//! Which files are looked after besides those of Waze: small ones that hold a sign-in, a
//! key or settings, wherever a power cut can ruin them.
//!
//! - what FordPiLink, the keys, Bluetooth and the Wi-Fi networks need ([`Part::Start`]).
//!   They are checked before the programs start that use them, and without SQLite
//! - the sign-ins of each Chromium profile, and of Android: its accounts, its keys, and
//!   the databases and settings of every app that the owner has installed, also later
//!   ([`Part::Later`]). They are checked once for each start of the Pi, while the picture
//!   for the car starts
//!
//! Nothing large and no cache is copied. An answer only has numbers: a file can be named
//! after an account, a phone or a network.

use std::collections::{BTreeMap, BTreeSet};

use super::*;

/// The users of Android's own system. On the Pi these numbers belong to other people.
pub(super) const ANDROID_USERS: RangeInclusive<u32> = 1_000..=1_999;
/// The apps of Google without which no other one is signed in. The rest of what Android
/// brings along makes its files anew.
const GOOGLE: [&str; 3] = [
    "com.google.android.gsf",
    "com.google.android.gms",
    "com.android.vending",
];
/// Larger files of an app are its data and not its sign-in ...
const MAX_DATABASE: u64 = 4 << 20;
const MAX_SETTINGS: u64 = 256 << 10;
/// ... and so much is copied of one app at most, the small files first.
const MAX_FILES: usize = 150;
const MAX_APP: u64 = 16 << 20;
/// One call begins no new file after this, so that a drive that goes on finds nothing at
/// work. The next call goes on.
const PORTION: Duration = Duration::from_secs(2);
const KEEP_BUDGET: Duration = Duration::from_secs(8);
/// A file that changes all the time is copied once in this time.
const CALM: Duration = Duration::from_secs(60);
/// On average so much is written to the card in a second at most ...
const PACE: u64 = 32 << 10;
/// ... so one call begins no new file after this much: the daemon waits 300 s at most.
const MAX_CALL: u64 = 5 << 20;
/// ... and the next look comes after so many seconds, or sooner when files wait.
const LOOK_AGAIN: u64 = 15;
const GO_ON: u64 = 5;
/// A file without an answer is asked again after this. Many of them would else take the
/// time of all others, call after call.
const ASK_AGAIN: Duration = Duration::from_secs(300);
/// The checks at a start.
const START_BUDGET: Duration = Duration::from_secs(2);
const LATER_BUDGET: Duration = Duration::from_secs(20);

/// Where somebody lives and works. "Delete learned places" is meant for the copies as well.
const USUAL_PLACES: &str = "usual_places.json";
/// Our own files that nobody can make anew, with what they hold.
const OURS: [(&[&str], &str, Form); 13] = [
    (&[], "settings.json", Form::Json),
    (&[], "phones.json", Form::Json),
    (&[], "pairings.json", Form::Json),
    (&[], "carplay_identity.json", Form::Json),
    (&[], "iap2_strategy.json", Form::Json),
    (&[], "destinations.json", Form::Json),
    (&[], "android_apps.json", Form::Json),
    (&[], USUAL_PLACES, Form::Json),
    (&[], "last-phone", Form::Text),
    (&[], "known_cars", Form::Text),
    (&[], "usb_serial", Form::Text),
    (&[], "iap2_device_uuid", Form::Text),
    (&["spotify"], "credentials.json", Form::Json),
];

/// Holds where the last call has stopped.
const NEXT: &str = "next";
/// See [`Places::turn`].
const LOCK: &str = "lock-others";

/// What is checked at which moment of a start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Start,
    Later,
}

pub fn heal(part: Part) -> Result<String> {
    if part == Part::Later {
        step_back();
    }
    let budget = match part {
        Part::Start => START_BUDGET,
        Part::Later => LATER_BUDGET,
    };
    on_the_pi(|places| {
        let places = Places {
            until: Instant::now() + budget,
            users: places.users.clone(),
            ..*places
        };
        let answer = places.heal_others(Path::new("/"), part)?;
        // For `power-check.sh`. In memory, like all that is only of this start.
        own_folder(places.work)?;
        let name = if part == Part::Start {
            "start"
        } else {
            "later"
        };
        let _ = std::fs::write(places.work.join(format!("healed.{name}")), &answer);
        Ok(answer)
    })
}

pub fn keep() -> Result<String> {
    step_back();
    on_the_pi(|places| {
        let now = Instant::now();
        let places = Places {
            until: now + KEEP_BUDGET,
            users: places.users.clone(),
            ..*places
        };
        places.keep_others(Path::new("/"), now + PORTION)
    })
}

/// How often each word was said of the files of each kind.
#[derive(Default)]
struct Count(BTreeMap<(&'static str, &'static str), u32>);

impl Count {
    fn add(&mut self, label: &'static str, word: &'static str) {
        *self.0.entry((label, word)).or_default() += 1;
    }

    fn answer(&self) -> String {
        let lines = self.0.iter();
        lines
            .map(|((label, word), n)| format!("{label}.{word}={n}\n"))
            .collect()
    }
}

/// The name of a copy, for a file of an app. `None` for one that would be mistaken for
/// something else, or that would not come back from its name. With the package and an ending
/// it still has to be the name of a file.
fn name_of(folder: &[String], file: &str) -> Option<String> {
    let parts = folder.iter().map(String::as_str).chain([file]);
    let name = parts.collect::<Vec<_>>().join("!");
    let clear = name.matches('!').count() == folder.len();
    let clear = clear && !file.ends_with(".old") && !name.contains(['/', '\n']);
    (clear && name.len() <= 150).then_some(name)
}

/// The file of an app that has this copy.
fn from_name(name: &str) -> Option<Known> {
    let mut parts: Vec<String> = name.split('!').map(str::to_owned).collect();
    let file = parts.pop()?;
    if file.is_empty() || parts.iter().any(|p| p.is_empty() || p == "..") {
        return None;
    }
    let form = form_in(&parts, &file)?;
    Some(file_in(name.to_owned(), parts, file, form))
}

fn file_in(name: String, folder: Vec<String>, file: String, form: Form) -> Known {
    Known {
        name,
        folder,
        file,
        kind: Kind::Kept,
        form,
        older: false,
        ours: false,
        newest: false,
    }
}

/// The folders of an app with small files of the kind that is worth it.
const APP_FOLDERS: [&[&str]; 5] = [
    &["databases"],
    &["shared_prefs"],
    &["files", "datastore"],
    // The sign-ins of the web pages inside apps.
    &["app_webview", "Default"],
    &["app_webview"],
];

/// What a file in one of these folders is, and `None` for one that is not copied.
fn form_in(folder: &[String], file: &str) -> Option<Form> {
    let folder: Vec<&str> = folder.iter().map(String::as_str).collect();
    let beside = BESIDE.iter().any(|end| file.ends_with(end));
    let cache = file.to_ascii_lowercase().contains("cache");
    match folder.as_slice() {
        ["databases"] if !cache && !beside => Some(Form::Database),
        ["shared_prefs"] if file.ends_with(".xml") => Some(Form::Xml),
        ["files", "datastore"] if file.ends_with("_pb") => Some(Form::Bytes),
        ["app_webview"] | ["app_webview", "Default"] if file == "Cookies" => Some(Form::Database),
        _ => None,
    }
}

/// The package in the name of a folder below `data/app`: `com.waze-` and random letters.
fn package_in(name: &str) -> Option<&str> {
    let (package, _) = name.split_once('-')?;
    super::super::valid_package(package).then_some(package)
}

impl Places<'_> {
    fn heal_others(&self, root: &Path, part: Part) -> Result<String> {
        let _turn = self.turn(LOCK, self.until);
        let mut count = Count::default();
        for group in self.groups(root, part, true) {
            if group.files.is_empty() {
                continue;
            }
            if (self.runs)(&group.run) {
                count.add(group.label, "busy");
                continue;
            }
            for file in &group.files {
                let word = self.word(&group, || self.heal_one(&group, file));
                count.add(group.label, word);
                // When it is gone later in this drive, the owner has removed it.
                if part == Part::Start && matches!(word, "ok" | "saved" | "restored") {
                    let note = self.seen(&group, &file.name);
                    if !note.exists() {
                        let _ = own_folder(self.work).map(|()| std::fs::write(note, ""));
                    }
                }
            }
        }
        Ok(count.answer())
    }

    /// The word for one file. No time and no damage of one keeps the others from theirs.
    fn word(&self, group: &Group, work: impl FnOnce() -> Result<&'static str>) -> &'static str {
        if Instant::now() >= self.until {
            return "late";
        }
        work().unwrap_or_else(|e| {
            // Without the name of the file.
            eprintln!("carlink-intent: a file of {}: {e:#}", group.label);
            "unknown"
        })
    }

    /// Makes copies of what has changed until `portion`. The caller asks again.
    fn keep_others(&self, root: &Path, portion: Instant) -> Result<String> {
        let Some(_turn) = self.turn(LOCK, Instant::now()) else {
            return Ok("busy\n".to_owned());
        };
        let (mut count, mut written, mut late) = (Count::default(), 0, false);
        let mut rest = LOOK_AGAIN;
        // On the card: short drives would else never come to the last apps.
        let next = self.kept.join(NEXT);
        let first = std::fs::read_to_string(&next).ok();
        let mut stopped = None;
        // Ours are few and quick, and never wait behind the apps.
        for part in [Part::Start, Part::Later] {
            let groups = self.groups(root, part, false);
            let all = groups.iter();
            let all = all.flat_map(|group| group.files.iter().map(move |file| (group, file)));
            let mut all: Vec<_> = all.collect();
            let place = |(group, file): (&Group, &Known)| format!("{}/{}", group.key, file.name);
            if part == Part::Later {
                let at = all.iter().position(|one| first == Some(place(*one)));
                all.rotate_left(at.unwrap_or(0));
            }
            for (group, file) in all {
                late |= Instant::now() >= portion || written >= MAX_CALL;
                if late {
                    if part == Part::Later {
                        stopped.get_or_insert_with(|| place((group, file)));
                    }
                    count.add(group.label, "waits");
                    continue;
                }
                let asked = self.work.join(format!("{}.{}.asked", group.key, file.name));
                if is_young(&asked) {
                    count.add(group.label, "unknown");
                    continue;
                }
                let mut size = 0;
                let word = self.word(group, || {
                    let (word, bytes) = self.keep_one(group, file, CALM)?;
                    size = bytes;
                    Ok(word)
                });
                match word {
                    "saved" => written += size,
                    "unknown" => {
                        rest = KEEP_BREATH;
                        let _ = own_folder(self.work).map(|()| std::fs::write(&asked, ""));
                    }
                    _ => {}
                }
                count.add(group.label, word);
            }
            for group in &groups {
                // One damaged folder keeps no other one from its copies.
                if let Err(e) = self.drop_removed(group) {
                    eprintln!("carlink-intent: old copies of {}: {e:#}", group.label);
                }
            }
        }
        if stopped != first {
            // Without it the next call begins with the first file.
            let _ = match &stopped {
                Some(place) => std::fs::write(&next, place),
                None => std::fs::remove_file(&next),
            };
        }
        if let Err(e) = self.drop_uninstalled() {
            eprintln!("carlink-intent: old copies of apps: {e:#}");
        }
        let rest = if late { GO_ON } else { rest };
        let rest = rest.max(written / PACE);
        Ok(format!("{}rest={rest}\n", count.answer()))
    }

    /// Everything of this part that is there. What cannot be read is left out: one app
    /// with a strange folder keeps no other one from its copies.
    ///
    /// With `copied` only the files of the apps that have a copy: at a start nothing can be
    /// done for the others.
    fn groups(&self, root: &Path, part: Part, copied: bool) -> Vec<Group> {
        let found = match part {
            Part::Start => vec![
                own_files(root),
                all_in(root, "etc/carlink/secrets", "key", Form::Text, |_| true),
                all_in(root, "etc/carlink", "config", Form::Text, |n| {
                    n.ends_with(".toml")
                }),
                bluetooth(root),
                all_in(
                    root,
                    "etc/NetworkManager/system-connections",
                    "wifi",
                    Form::Ini,
                    |_| true,
                ),
                all_in(root, "etc/netplan", "wifi", Form::Text, |n| {
                    n.ends_with(".yaml")
                }),
            ],
            Part::Later => {
                let mut found = vec![browsers(root)];
                found.push(self.android_system());
                found.push(self.apps(copied));
                found
            }
        };
        let mut groups = Vec::new();
        for some in found {
            match some {
                Ok(some) => groups.extend(some),
                Err(e) => eprintln!("carlink-intent: some files are left out: {e:#}"),
            }
        }
        groups
    }

    /// The accounts on Android and its keys. Without them every app is signed out.
    fn android_system(&self) -> Result<Vec<Group>> {
        let mut groups = Vec::new();
        for (key, folder, files) in [
            ("ce", &["system_ce", "0"][..], &["accounts_ce.db"][..]),
            ("de", &["system_de", "0"], &["accounts_de.db"]),
            ("system", &["system"], &["locksettings.db"]),
            ("keystore", &["misc", "keystore"], &["persistent.sqlite"]),
        ] {
            let Some(data) = self.android_data()? else {
                break;
            };
            let Some(home) = or_left_out(data.below(folder)) else {
                continue;
            };
            let uid = Owner::of(&home.meta()?).uid;
            let ours = self.nobody.is_none() || ANDROID_USERS.contains(&uid);
            if !ours {
                continue;
            }
            let files = files.iter().map(|file| {
                let name = (*file).to_owned();
                file_in(name.clone(), Vec::new(), name, Form::Database)
            });
            groups.push(Group {
                key: format!("android.{key}"),
                label: "android",
                home,
                uid,
                run: Run::Android,
                files: files.collect(),
            });
        }
        Ok(groups)
    }

    /// `/data` of Android: the folder above the one with the data of the apps.
    fn android_data(&self) -> Result<Option<Folder>> {
        let Some(base) = Folder::open(self.apps.0)? else {
            return Ok(None);
        };
        let (_, above) = self.apps.1.split_last().context("no folder of the apps")?;
        Ok(base.below(above)?)
    }

    /// The apps that the owner has installed, and Google's own.
    fn installed(&self) -> Result<BTreeSet<String>> {
        let mut found = BTreeSet::new();
        let Some(data) = self.android_data()? else {
            return Ok(found);
        };
        let Some(apps) = data.folder("app")? else {
            return Ok(found);
        };
        for name in apps.names()? {
            if let Some(package) = package_in(&name) {
                found.insert(package.to_owned());
            } else if name.starts_with("~~")
                && let Ok(Some(below)) = apps.folder(&name)
                && let Ok(names) = below.names()
            {
                found.extend(
                    names
                        .iter()
                        .filter_map(|n| package_in(n))
                        .map(str::to_owned),
                );
            }
        }
        if !found.is_empty() {
            found.extend(GOOGLE.map(str::to_owned));
        }
        Ok(found)
    }

    fn apps(&self, copied: bool) -> Result<Vec<Group>> {
        let mut groups = Vec::new();
        for package in self.installed()? {
            let group = || -> Result<Option<Group>> {
                let Some(mut app) = self.app(&package)? else {
                    return Ok(None);
                };
                app.key = key_of(&package);
                app.files = if copied {
                    self.copied(&app.key)?
                } else {
                    small_files(&app)?
                };
                Ok(Some(app))
            };
            match group() {
                Ok(group) => groups.extend(group),
                Err(e) => eprintln!("carlink-intent: an app is left out: {e:#}"),
            }
        }
        Ok(groups)
    }

    /// The files that have a copy.
    fn copied(&self, key: &str) -> Result<Vec<Known>> {
        let Some(kept) = Folder::open(&self.kept.join(key))? else {
            return Ok(Vec::new());
        };
        let names = kept.names()?;
        let names = names.iter().filter(|n| !n.ends_with(".old.db"));
        let names = names.filter_map(|n| n.strip_suffix(".db"));
        Ok(names.filter_map(from_name).collect())
    }

    /// Of a phone, a network or a key that was there since this start of the Pi, and that
    /// the owner has removed, nothing stays with us.
    fn drop_removed(&self, group: &Group) -> Result<()> {
        if group.run != Run::Nobody {
            return Ok(());
        }
        let there: BTreeSet<&str> = group.files.iter().map(|f| f.name.as_str()).collect();
        let Some(kept) = Folder::open(&self.kept.join(&group.key))? else {
            return Ok(());
        };
        for copy in kept.names()? {
            let name = copy.strip_suffix(".db").filter(|n| !n.ends_with(".old"));
            let Some(name) = name.filter(|n| !there.contains(n)) else {
                continue;
            };
            let note = self.seen(group, name);
            if note.exists() {
                let gone = file_in(name.to_owned(), Vec::new(), String::new(), Form::Bytes);
                self.forget(group, &gone)?;
                std::fs::remove_file(note)?;
            }
        }
        Ok(())
    }

    /// Of an app that the owner has removed nothing stays with us. Only when Android's list
    /// can be read, and not at a start: then a damage may look like it.
    fn drop_uninstalled(&self) -> Result<()> {
        let there = self.installed()?;
        let Some(data) = self.all_apps()?.filter(|_| !there.is_empty()) else {
            return Ok(());
        };
        for entry in std::fs::read_dir(self.kept)?.flatten() {
            let name = entry.file_name();
            let Some(package) = name.to_str().and_then(|n| n.strip_prefix(APP)) else {
                continue;
            };
            if !there.contains(package) && data.folder(package)?.is_none() {
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }
}

/// One folder that cannot be read (a file in its place, a damaged file system) keeps none of
/// the others from their turn.
fn or_left_out<T>(folder: std::io::Result<Option<T>>) -> Option<T> {
    folder.unwrap_or_else(|e| {
        eprintln!("carlink-intent: a folder is left out: {e}");
        None
    })
}

/// Whether this note was made a short time ago. The clock may jump: then it was not.
fn is_young(note: &Path) -> bool {
    let at = std::fs::metadata(note).and_then(|m| m.modified()).ok();
    at.is_some_and(|at| at.elapsed().is_ok_and(|age| age < ASK_AGAIN))
}

const APP: &str = "app.";

fn key_of(package: &str) -> String {
    format!("{APP}{package}")
}

/// The small files of an app that are worth a copy.
fn small_files(app: &Group) -> Result<Vec<Known>> {
    let mut found = Vec::new();
    for folder in APP_FOLDERS {
        let Some(at) = app.home.again()?.below(folder)? else {
            continue;
        };
        let folder: Vec<String> = folder.iter().map(|f| (*f).to_owned()).collect();
        for file in at.names()? {
            let Some(form) = form_in(&folder, &file) else {
                continue;
            };
            let (Some(name), Ok(Some((open, _)))) =
                (name_of(&folder, &file), at.file_of(&file, app.uid))
            else {
                continue;
            };
            let size = open.metadata()?.len();
            let max = if form == Form::Database {
                MAX_DATABASE
            } else {
                MAX_SETTINGS
            };
            if (1..=max).contains(&size) {
                found.push((size, file_in(name, folder.clone(), file, form)));
            }
        }
    }
    found.sort_by(|a, b| (a.0, &a.1.name).cmp(&(b.0, &b.1.name)));
    let mut sum = 0;
    let fits = found.into_iter().take(MAX_FILES).take_while(|(size, _)| {
        sum += size;
        sum <= MAX_APP
    });
    Ok(fits.map(|(_, known)| known).collect())
}

/// One of our own, or of a program that starts after the check.
fn plain(name: String, folder: Vec<String>, file: String, form: Form) -> Known {
    Known {
        ours: true,
        ..file_in(name, folder, file, form)
    }
}

fn own_files(root: &Path) -> Result<Vec<Group>> {
    let Some(home) = Folder::open(&root.join("var/lib/carlink"))? else {
        return Ok(Vec::new());
    };
    let files = OURS.into_iter().filter_map(|(folder, file, form)| {
        let folder: Vec<String> = folder.iter().map(|f| (*f).to_owned()).collect();
        let known = plain(name_of(&folder, file)?, folder, file.to_owned(), form);
        Some(Known {
            newest: file == USUAL_PLACES,
            ..known
        })
    });
    Ok(vec![Group {
        key: "own".to_owned(),
        label: "own",
        uid: Owner::of(&home.meta()?).uid,
        home,
        run: Run::Nobody,
        files: files.collect(),
    }])
}

/// The ordinary files in a folder of the system. They belong to who owns the folder.
fn all_in(
    root: &Path,
    folder: &str,
    label: &'static str,
    form: Form,
    wanted: impl Fn(&str) -> bool,
) -> Result<Vec<Group>> {
    let Some(home) = Folder::open(&root.join(folder))? else {
        return Ok(Vec::new());
    };
    let names = home.names()?.into_iter();
    // Half of a new file has a name with a dot in front or an ending like these.
    // `.new` is a network that `wifi-add` has not finished.
    let halves = [".tmp", ".new"];
    let whole = |n: &String| {
        !n.starts_with('.') && !n.contains(".fpl-") && !halves.iter().any(|end| n.ends_with(end))
    };
    let names = names.filter(|n| whole(n) && wanted(n));
    let files = names.filter_map(|n| Some(plain(name_of(&[], &n)?, Vec::new(), n, form)));
    let mut files: Vec<Known> = files.collect();
    for file in &mut files {
        // These writers can leave an empty file after a cut. Ours cannot.
        file.ours = label != "wifi";
    }
    files.truncate(MAX_FILES);
    Ok(vec![Group {
        key: folder.replace('/', "."),
        label,
        uid: Owner::of(&home.meta()?).uid,
        home,
        run: Run::Nobody,
        files,
    }])
}

/// In an address of Bluetooth. A test on Windows cannot have such a name.
const BETWEEN: char = if cfg!(windows) { '-' } else { ':' };

/// The keys of the paired phones: `<adapter>/<phone>/info`.
fn bluetooth(root: &Path) -> Result<Vec<Group>> {
    let Some(home) = Folder::open(&root.join("var/lib/bluetooth"))? else {
        return Ok(Vec::new());
    };
    let is_address = |name: &String| {
        let mut parts = name.split(BETWEEN);
        name.len() == 17 && parts.all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    let mut files = Vec::new();
    for adapter in home.names()?.into_iter().filter(is_address) {
        let Some(at) = or_left_out(home.folder(&adapter)) else {
            continue;
        };
        let Some(phones) = or_left_out(at.names().map(Some)) else {
            continue;
        };
        let mut add = |folder: Vec<String>, file: &str| {
            if let Some(name) = name_of(&folder, file) {
                files.push(file_in(name, folder, file.to_owned(), Form::Ini));
            }
        };
        add(vec![adapter.clone()], "settings");
        for phone in phones.into_iter().filter(is_address) {
            add(vec![adapter.clone(), phone], "info");
        }
    }
    files.truncate(MAX_FILES);
    Ok(vec![Group {
        key: "bluetooth".to_owned(),
        label: "bluetooth",
        uid: Owner::of(&home.meta()?).uid,
        home,
        run: Run::Nobody,
        files,
    }])
}

/// The sign-ins of every profile of Chromium: YouTube, the sign-in window, Starlink, and each
/// one that comes later beside them. A cookie for one session only is in the same file; the
/// folder `Sessions` only has the open pages.
fn browsers(root: &Path) -> Result<Vec<Group>> {
    let base = root.join("var/lib/carlink");
    let Some(all) = Folder::open(&base)? else {
        return Ok(Vec::new());
    };
    let uid = Owner::of(&all.meta()?).uid;
    let mut groups = Vec::new();
    for name in all.names()? {
        if name != "chromium" && !name.starts_with("chromium-") {
            continue;
        }
        let Some(home) = or_left_out(all.folder(&name)) else {
            continue;
        };
        let files = [&["Default"][..], &["Default", "Network"]].map(|folder| {
            let folder: Vec<String> = folder.iter().map(|f| (*f).to_owned()).collect();
            let name = format!("{}!Cookies", folder.join("!"));
            file_in(name, folder, "Cookies".to_owned(), Form::Database)
        });
        groups.push(Group {
            key: format!("web.{name}"),
            label: "web",
            home,
            uid,
            run: Run::Browser(base.join(&name)),
            files: files.into(),
        });
    }
    Ok(groups)
}

#[cfg(test)]
#[path = "others_tests.rs"]
mod tests;
