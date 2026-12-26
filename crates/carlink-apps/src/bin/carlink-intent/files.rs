//! Mends the databases of an app after a power cut.
//!
//! The car cuts the power without a word, and an app that writes at that moment can be
//! left with a damaged SQLite file. Waze then shows no roads, start after start, until
//! its tiles are deleted. Of Waze the files in [`WAZE`] are looked after, of everything
//! else the small files that hold a sign-in, a key or settings ([`others`]):
//!
//! - a **cache** that is damaged is removed. The app loads it anew
//! - of a file with a sign-in, places or settings two good copies are **kept** in a
//!   folder that only root can read: the last one, and an older one that a file with less
//!   in it never replaces. A copy is put back only when the file itself is proven to be
//!   damaged. Such a file is never just removed, and one that is gone takes no copy
//!   with it
//!
//! While the truck is parked the last copy is made again as soon as such a file has
//! changed, also when the app runs ([`keep`]): the next thing may be the power cut.
//!
//! Next to a copy its sums are noted. At a start a file that is still the one that was
//! copied is known to be whole without SQLite, which would take too long for all apps.
//!
//! Nothing here opens the file of an app with SQLite. It is copied together with its
//! `-wal` and `-journal`, and the copy is checked: SQLite first finishes there what the
//! power cut left open, as the app would, and the original stays as it is. The check is
//! SQLite's own `quick_check`, through the Python that Waydroid itself needs, and it runs
//! with the rights of the app and not as root. When anything is not clear (no Python, no
//! time, an unknown error) the answer is `unknown` and nothing changes.
//!
//! `quick_check` looks at how the pages hang together and not at what the values say. A
//! flipped bit inside a picture or a text is not found, and neither is a whole lost page
//! when it holds only the end of a large value. `ok` means that SQLite can read the file,
//! not that all of it is right.

use std::fs::File;
use std::io::{Read, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use super::{SHELL_DEADLINE, WAZE_PACKAGE, run_script};

#[path = "others.rs"]
pub mod others;

/// The data of the apps, as the Pi sees them: a part that belongs to root, and what is
/// below it, where nothing is taken on trust.
const APPS: (&str, &[&str]) = (
    "/var/lib/carlink",
    &[".local", "share", "waydroid", "data", "data"],
);
/// The good copies. Not below `/var/lib/carlink`, where another user can write.
const KEPT: &str = "/var/lib/carlink-keep";
/// Where a copy is checked: in memory.
const WORK: &str = "/run/carlink-db";
const PYTHON: &str = "/usr/bin/python3";
/// The users that Android gives to apps.
const APP_USERS: RangeInclusive<u32> = 10_000..=19_999;
/// All files of one call. The daemon waits 27 s, and Android needs longer to start.
const BUDGET: Duration = Duration::from_secs(12);
/// An app that was just stopped is gone after this.
const ENDS: Duration = Duration::from_millis(1500);
/// Larger caches, and larger files of the other kind, are not looked at.
const MAX_CACHE: u64 = 256 << 20;
const MAX_KEPT: u64 = 32 << 20;
/// Of a larger file of most apps no older copy is kept: it would double what is written.
const MAX_OLDER: u64 = 512 << 10;
/// So much is written to the card in a second at most while the truck is parked. A file
/// of 600 kB may follow each change after 5 s, a larger one waits longer.
const KEEP_PACE: u64 = 128 << 10;
/// After a check without an answer it is not made again before this, in seconds.
const KEEP_BREATH: u64 = 30;
/// The kernel tells the time of a change in steps of up to 10 ms. Two changes in one step
/// look like one, so a copy begins only when a file was left alone for so long.
const STEP: Duration = Duration::from_millis(20);
/// What SQLite puts beside a database.
const BESIDE: [&str; 3] = ["-wal", "-shm", "-journal"];
/// What Android leaves in the folder of an app whose data the owner cleared.
const CLEARED: [&str; 3] = ["cache", "code_cache", "lib"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Cache,
    Kept,
}

/// How it is told whether a file is whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// SQLite looks at a copy.
    Database,
    Json,
    /// Sections with a name in brackets.
    Ini,
    /// The settings of an Android app, as text or in Android's own form.
    Xml,
    Text,
    /// Nothing is known but that it is not all zeros.
    Bytes,
}

/// A file that is looked after.
#[derive(Debug)]
struct Known {
    /// Its name in the answer, and that of its good copy.
    name: String,
    folder: Vec<String>,
    file: String,
    kind: Kind,
    form: Form,
    /// Whether an older copy is kept also when the file is larger than [`MAX_OLDER`].
    older: bool,
    /// Its writer replaces it as a whole. One that is empty was emptied on purpose, and one
    /// that goes while the Pi runs was removed on purpose: its copies go too.
    ours: bool,
    /// Only the newest state is kept: what the owner deletes in it goes from the copy too,
    /// and with the file the copy goes in any case.
    newest: bool,
}

/// The tiles come first. That they are only a cache is proven: Waze made them anew, and
/// kept its sign-in and its route. Where the other two are is a guess (both places are
/// looked at); one that is not there is left out.
const WAZE: [(&str, &[&str], &str, Kind); 5] = [
    ("tiles", &["waze", "maps"], "tiles_nt.db", Kind::Cache),
    ("user", &[], "user.db", Kind::Kept),
    ("user-2", &["waze"], "user.db", Kind::Kept),
    ("config", &[], "waze_config.db", Kind::Kept),
    ("config-2", &["waze"], "waze_config.db", Kind::Kept),
];

/// Who may have a file open.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Run {
    /// Every program of an Android app has this user.
    User(u32),
    /// All of Android.
    Android,
    /// The Chromium with this profile.
    Browser(PathBuf),
    /// Checked before the programs start that use it.
    Nobody,
}

/// Files below one folder that belong to one user.
struct Group {
    /// The folder of the good copies.
    key: String,
    /// The only name of it in an answer: a file can be named after an account.
    label: &'static str,
    home: Folder,
    uid: u32,
    run: Run,
    files: Vec<Known>,
}

/// Prints one word. `empty` is a file without a single table. A row that only says that
/// a value breaks a rule of the app is no damage. An error counts as damage only when it
/// is SQLITE_CORRUPT or SQLITE_NOTADB.
///
/// With `compare` it says whether `x.db` may take the place of the older `old.db`:
/// `poorer` when a table is gone or has lost all its rows, or when less than half of the
/// rows or of the pages is left. So does a new file look that an app made after it lost
/// the old one.
///
/// With `copy` it says `foreign` for a file that is whole for its app and not for us: one
/// that the app encrypts, or that a newer SQLite made. An app can change to that with an
/// update, and the old copy must not take the place of the new file then. A cut leaves
/// zeros or a part of the old file, and never a beginning that looks like chance.
const CHECK: &str = r#"
import sqlite3, sys, time
end = time.monotonic() + float(sys.argv[1])
def connect(path):
    c = sqlite3.connect(path, timeout=0.5, isolation_level=None)
    c.text_factory = lambda b: b.decode("utf-8", "replace")
    c.set_progress_handler(lambda: time.monotonic() > end, 5000)
    return c
def rule(row):
    first = row.split("\n")[0]
    return row == "ok" or first.startswith("CHECK constraint failed in ") or " value in " in first
def check(c):
    c.execute("PRAGMA trusted_schema=OFF")
    if not c.execute("PRAGMA page_count").fetchone()[0]:
        return "empty"
    rows = [str(r[0]) for r in c.execute("PRAGMA quick_check(20)")]
    return "ok" if rows and all(rule(r) for r in rows) else "damaged"
def slow(*_):
    if time.monotonic() > end:
        raise TimeoutError
def shape(c):
    tables = c.execute("SELECT name FROM sqlite_master WHERE type='table' AND sql NOT LIKE 'CREATE VIRTUAL%'")
    names = [r[0] for r in tables.fetchall()]
    count = lambda n: c.execute('SELECT count(*) FROM "%s"' % n.replace('"', '""')).fetchone()[0]
    pages = c.execute("PRAGMA page_count").fetchone()[0]
    return {n: count(n) for n in names}, pages
def poorer(new, old):
    (new, new_pages), (old, old_pages) = new, old
    lost = any(n not in new or (old[n] and not new[n]) for n in old)
    return lost or 2 * sum(new.values()) < sum(old.values()) or 2 * new_pages < old_pages
def compare(c):
    old = connect("old.db")
    try:
        try:
            if check(old) != "ok":
                return "ok"
        except sqlite3.DatabaseError as e:
            if getattr(e, "sqlite_errorcode", 0) & 255 in (11, 26):
                return "ok"
            raise
        return "poorer" if poorer(shape(c), shape(old)) else "ok"
    finally:
        old.close()
def foreign(e):
    code, text = getattr(e, "sqlite_errorcode", 0) & 255, str(e)
    if code == 11 and "malformed database schema" in text:
        return any(w in text for w in (" - near ", " - no such ", " - unknown ", " - unsupported "))
    if code != 26:
        return False
    with open("x.db", "rb") as f:
        head = f.read(512)
    same = sum(a == b for a, b in zip(head, b"SQLite format 3\0"))
    return len(head) == 512 and any(head[:16]) and same < 8
def work():
    c = connect("x.db")
    try:
        word = check(c)
        if word == "ok" and sys.argv[2] == "compare":
            return compare(c)
        if word != "ok" or sys.argv[2] != "copy":
            return word
        good = connect("good.db")
        try:
            c.backup(good, pages=256, progress=slow)
            return "ok" if check(good) == "ok" else "unknown"
        finally:
            good.close()
    finally:
        c.close()
try:
    print(work())
except sqlite3.DatabaseError as e:
    if sys.argv[2] == "copy" and foreign(e):
        print("foreign")
    else:
        print("damaged" if getattr(e, "sqlite_errorcode", 0) & 255 in (11, 26) else "unknown")
except Exception:
    print("unknown")
"#;

/// What the check says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Good,
    Damaged,
    Unknown,
    /// Not made for our SQLite, see [`CHECK`]. It is neither copied nor mended.
    Foreign,
    /// The app wrote while the copy was made, so it says nothing.
    Changing,
    /// No copy is made of it. Asking again changes nothing.
    Large,
}

fn found(stdout: &str) -> Found {
    match stdout.trim() {
        "ok" => Found::Good,
        "damaged" | "empty" => Found::Damaged,
        "foreign" => Found::Foreign,
        _ => Found::Unknown,
    }
}

/// Who a file belongs to, and who may read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Owner {
    uid: u32,
    gid: u32,
    mode: u32,
}

impl Owner {
    #[cfg(unix)]
    fn of(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode() & 0o777,
        }
    }

    #[cfg(not(unix))]
    fn of(_: &std::fs::Metadata) -> Self {
        Self {
            uid: *APP_USERS.start(),
            gid: 0,
            mode: 0o600,
        }
    }

    /// The same user, and nobody else may read it.
    fn alone(self) -> Self {
        Self {
            mode: 0o600,
            ..self
        }
    }

    fn give(self, file: &File) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, fchown};
            fchown(file, Some(self.uid), Some(self.gid))?;
            file.set_permissions(std::fs::Permissions::from_mode(self.mode))?;
        }
        #[cfg(not(unix))]
        let _ = file;
        Ok(())
    }
}

/// An open folder. On the Pi no step below it follows a symbolic link: the app, and the
/// user of the daemon, could have put one there.
struct Folder {
    #[cfg(target_os = "linux")]
    at: std::os::fd::OwnedFd,
    #[cfg(not(target_os = "linux"))]
    at: PathBuf,
}

#[cfg(target_os = "linux")]
impl Folder {
    fn open(path: &Path) -> std::io::Result<Option<Self>> {
        there(File::open(path).map(|f| Self { at: f.into() }))
    }

    /// The same folder once more, to go on from.
    fn again(&self) -> std::io::Result<Self> {
        let at = self.at.try_clone()?;
        Ok(Self { at })
    }

    fn at(&self, name: &str, flags: rustix::fs::OFlags) -> std::io::Result<std::os::fd::OwnedFd> {
        use rustix::fs::{Mode, OFlags, openat};
        let flags = flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        Ok(openat(&self.at, name, flags, Mode::RUSR | Mode::WUSR)?)
    }

    fn folder(&self, name: &str) -> std::io::Result<Option<Self>> {
        use rustix::fs::OFlags;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY;
        there(self.at(name, flags).map(|at| Self { at }))
    }

    fn meta(&self) -> std::io::Result<std::fs::Metadata> {
        File::from(self.at.try_clone()?).metadata()
    }

    fn read(&self, name: &str) -> std::io::Result<Option<File>> {
        there(self.at(name, rustix::fs::OFlags::RDONLY).map(File::from))
    }

    fn create(&self, name: &str) -> std::io::Result<File> {
        may_go_on()?;
        use rustix::fs::OFlags;
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL;
        self.at(name, flags).map(File::from)
    }

    fn remove(&self, name: &str) -> std::io::Result<()> {
        may_go_on()?;
        let gone = rustix::fs::unlinkat(&self.at, name, rustix::fs::AtFlags::empty());
        there(gone.map_err(std::io::Error::from)).map(|_| ())
    }

    fn rename(&self, from: &str, to: &str) -> std::io::Result<()> {
        may_go_on()?;
        Ok(rustix::fs::renameat(&self.at, from, &self.at, to)?)
    }

    /// The names in it.
    fn names(&self) -> std::io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in rustix::fs::Dir::read_from(&self.at)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        names.retain(|name| name != "." && name != "..");
        Ok(names)
    }

    /// Changes of names in it are on the card after this.
    fn sync(&self) -> std::io::Result<()> {
        may_go_on()?;
        Ok(rustix::fs::fsync(&self.at)?)
    }
}

/// Before each change on the card. A test can have the power go here.
#[cfg(not(test))]
fn may_go_on() -> std::io::Result<()> {
    Ok(())
}
#[cfg(test)]
use tests::may_go_on;

/// Only for the tests on another computer.
#[cfg(not(target_os = "linux"))]
impl Folder {
    fn open(path: &Path) -> std::io::Result<Option<Self>> {
        let at = path.to_owned();
        Ok(path.is_dir().then_some(Self { at }))
    }

    fn again(&self) -> std::io::Result<Self> {
        let at = self.at.clone();
        Ok(Self { at })
    }

    fn folder(&self, name: &str) -> std::io::Result<Option<Self>> {
        Self::open(&self.at.join(name))
    }

    fn meta(&self) -> std::io::Result<std::fs::Metadata> {
        std::fs::metadata(&self.at)
    }

    fn read(&self, name: &str) -> std::io::Result<Option<File>> {
        there(File::open(self.at.join(name)))
    }

    fn create(&self, name: &str) -> std::io::Result<File> {
        may_go_on()?;
        File::create_new(self.at.join(name))
    }

    fn remove(&self, name: &str) -> std::io::Result<()> {
        may_go_on()?;
        there(std::fs::remove_file(self.at.join(name))).map(|_| ())
    }

    fn rename(&self, from: &str, to: &str) -> std::io::Result<()> {
        may_go_on()?;
        std::fs::rename(self.at.join(from), self.at.join(to))
    }

    fn names(&self) -> std::io::Result<Vec<String>> {
        let all = std::fs::read_dir(&self.at)?;
        all.map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect()
    }

    fn sync(&self) -> std::io::Result<()> {
        may_go_on()?;
        Ok(())
    }
}

/// `None` for something that is not there.
fn there<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Length and time of the last change of a file.
type Stamp = Option<(u64, Option<SystemTime>)>;

impl Folder {
    fn below(self, names: &[impl AsRef<str>]) -> std::io::Result<Option<Self>> {
        let mut at = self;
        for name in names {
            match at.folder(name.as_ref())? {
                Some(next) => at = next,
                None => return Ok(None),
            }
        }
        Ok(Some(at))
    }

    /// An ordinary file of this user.
    fn file_of(&self, name: &str, uid: u32) -> Result<Option<(File, Owner)>> {
        let Some(file) = self.read(name)? else {
            return Ok(None);
        };
        let meta = file.metadata()?;
        let owner = Owner::of(&meta);
        if !meta.is_file() || owner.uid != uid {
            bail!("not a file of the app");
        }
        Ok(Some((file, owner)))
    }

    /// Writes the file that will replace another one to the card, beside it.
    fn lay(&self, name: &str, bytes: &[u8], owner: Owner) -> Result<String> {
        let new = format!("{name}.fpl-new");
        self.remove(&new)?;
        let mut file = self.create(&new)?;
        let written = file
            .write_all(bytes)
            .and_then(|()| owner.give(&file))
            .and_then(|()| may_go_on())
            .and_then(|()| file.sync_all());
        drop(file);
        if let Err(e) = written {
            let _ = self.remove(&new);
            return Err(e.into());
        }
        Ok(new)
    }

    /// Replaces a file as a whole: after a power cut the old or the new one is there.
    fn put(&self, name: &str, bytes: &[u8], owner: Owner) -> Result<()> {
        let new = self.lay(name, bytes, owner)?;
        self.swap(&new, name)
    }

    fn swap(&self, new: &str, name: &str) -> Result<()> {
        if let Err(e) = self.rename(new, name) {
            let _ = self.remove(new);
            return Err(e.into());
        }
        Ok(self.sync()?)
    }

    /// When and how a database was changed last.
    fn stamp(&self, name: &str) -> [Stamp; 3] {
        ["", "-wal", "-journal"].map(|beside| {
            let file = self.read(&format!("{name}{beside}")).ok().flatten()?;
            let meta = file.metadata().ok()?;
            Some((meta.len(), meta.modified().ok()))
        })
    }

    /// The stamp of a database that nobody writes at this moment: each later change is
    /// seen as another stamp.
    fn settled(&self, name: &str) -> Option<[Stamp; 3]> {
        let stamp = self.stamp(name);
        thread::sleep(STEP);
        (self.stamp(name) == stamp).then_some(stamp)
    }
}

/// A folder of our own, made when it is missing.
fn own_folder(path: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    super::ensure_private_dir(path, rustix::process::geteuid().as_raw())?;
    #[cfg(not(target_os = "linux"))]
    std::fs::create_dir_all(path)?;
    Ok(())
}

/// What an examination of a file has found.
struct Looked {
    found: Found,
    /// The good copy that SQLite made, or the file itself. Empty for a cache.
    good: Vec<u8>,
    /// The sum of the file and of what SQLite has put beside it.
    sum: String,
}

/// The folder in which one copy is checked. It goes with this value.
struct Bench(PathBuf);

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Where everything is. The tests have their own.
struct Places<'a> {
    apps: (&'a Path, &'a [&'a str]),
    kept: &'a Path,
    work: &'a Path,
    python: &'a str,
    users: RangeInclusive<u32>,
    /// Whether somebody may have the files open.
    runs: &'a dyn Fn(&Run) -> bool,
    /// Who checks the files of Android's system: its users are other people on the Pi.
    nobody: Option<u32>,
    until: Instant,
}

/// Checks the files of an app that does not run, and mends what is damaged.
pub fn heal(package: &str) -> Result<String> {
    on_the_pi(|places| places.heal(package))
}

/// Checks the caches of an app that runs, and changes nothing.
pub fn look(package: &str) -> Result<String> {
    step_back();
    on_the_pi(|places| places.look(package))
}

/// Makes the good copies of an app that may run, and changes nothing of the app.
pub fn keep(package: &str) -> Result<String> {
    step_back();
    on_the_pi(|places| places.keep(package))
}

/// The picture for the car goes first.
fn step_back() {
    #[cfg(target_os = "linux")]
    let _ = rustix::process::nice(10);
}

fn on_the_pi(work: impl FnOnce(&Places<'_>) -> Result<String>) -> Result<String> {
    work(&Places {
        apps: (Path::new(APPS.0), APPS.1),
        kept: Path::new(KEPT),
        work: Path::new(WORK),
        python: PYTHON,
        users: APP_USERS,
        runs: &may_run,
        nobody: Some(65_534),
        until: Instant::now() + BUDGET,
    })
}

fn may_run(run: &Run) -> bool {
    match run {
        // Android's programs are seen from the Pi with their users.
        Run::User(uid) => {
            any_program(|program| program.metadata().is_ok_and(|m| Owner::of(&m).uid == *uid))
        }
        Run::Android => super::android::is_there(),
        Run::Browser(profile) => {
            let wanted = format!("--user-data-dir={}", profile.display());
            any_program(|program| {
                let line = std::fs::read(program.join("cmdline")).unwrap_or_default();
                line.split(|b| *b == 0).any(|a| a == wanted.as_bytes())
            })
        }
        Run::Nobody => false,
    }
}

fn any_program(mut is: impl FnMut(&Path) -> bool) -> bool {
    // When nobody can tell, it may run.
    let Ok(all) = std::fs::read_dir("/proc") else {
        return true;
    };
    all.flatten().any(|entry| {
        let name = entry.file_name();
        let number = |n: &str| n.bytes().all(|b| b.is_ascii_digit());
        name.to_str().is_some_and(number) && is(&entry.path())
    })
}

/// The known files of an app.
fn files_of(package: &str) -> Vec<Known> {
    if package != WAZE_PACKAGE {
        return Vec::new();
    }
    let known = |(name, folder, file, kind): (&str, &[&str], &str, Kind)| Known {
        name: name.to_owned(),
        folder: folder.iter().map(|f| (*f).to_owned()).collect(),
        file: file.to_owned(),
        kind,
        form: Form::Database,
        older: true,
        ours: false,
        newest: false,
    };
    WAZE.into_iter().map(known).collect()
}

/// Whether the content of a file that is no database is whole.
fn look_at(form: Form, bytes: &[u8]) -> Found {
    let text = std::str::from_utf8(bytes).ok();
    let text = text.map(str::trim).filter(|t| !t.contains('\0'));
    let good = match form {
        Form::Database => return Found::Unknown,
        Form::Json => serde_json::from_slice::<serde::de::IgnoredAny>(bytes).is_ok(),
        Form::Ini => text.is_some_and(|t| t.lines().any(|l| l.trim_start().starts_with('['))),
        Form::Xml => {
            bytes.starts_with(b"ABX\0")
                || text.is_some_and(|t| t.starts_with('<') && t.ends_with('>'))
        }
        Form::Text => text.is_some_and(|t| !t.is_empty()),
        Form::Bytes => bytes.iter().any(|b| *b != 0),
    };
    if good { Found::Good } else { Found::Damaged }
}

fn sum_of(bytes: &[u8]) -> String {
    hex(Sha256::new_with_prefix(bytes))
}

fn hex(sum: Sha256) -> String {
    sum.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

impl Places<'_> {
    /// The folder with the data of all apps.
    fn all_apps(&self) -> Result<Option<Folder>> {
        let Some(base) = Folder::open(self.apps.0)? else {
            return Ok(None);
        };
        Ok(base.below(self.apps.1)?)
    }

    /// The known files of an app. `None` when the app is not there.
    fn app(&self, package: &str) -> Result<Option<Group>> {
        let Some(all) = self.all_apps()? else {
            return Ok(None);
        };
        let Some(home) = all.folder(package)? else {
            return Ok(None);
        };
        let uid = Owner::of(&home.meta()?).uid;
        if !self.users.contains(&uid) {
            bail!("the folder of the app belongs to somebody else");
        }
        Ok(Some(Group {
            key: package.to_owned(),
            label: "app",
            home,
            uid,
            run: Run::User(uid),
            files: files_of(package),
        }))
    }

    /// `true` when the app goes on running for a while.
    fn stays(&self, run: &Run) -> bool {
        let until = Instant::now() + ENDS;
        while (self.runs)(run) {
            if Instant::now() >= until {
                return true;
            }
            thread::sleep(Duration::from_millis(100));
        }
        false
    }

    fn heal(&self, package: &str) -> Result<String> {
        let Some(app) = self.app(package)? else {
            return Ok("absent\n".to_owned());
        };
        if self.stays(&app.run) {
            return Ok("busy\n".to_owned());
        }
        // A `keep` that is at work ends soon. Without the turn it is still right to mend.
        let _turn = self.turn("lock", self.until);
        Ok(answers(&app.files, |file| self.heal_one(&app, file)))
    }

    fn look(&self, package: &str) -> Result<String> {
        let Some(app) = self.app(package)? else {
            return Ok("absent\n".to_owned());
        };
        let caches = app.files.iter().filter(|f| f.kind == Kind::Cache);
        Ok(answers(caches, |file| {
            let Some(folder) = app.home.again()?.below(&file.folder)? else {
                return Ok("missing");
            };
            let Some(before) = folder.settled(&file.file) else {
                return Ok("changing");
            };
            // In memory: it is forgotten with each start of the Pi.
            let note = self.work.join(format!("{package}.{}.looked", file.name));
            let stamp = format!("{before:?}");
            if std::fs::read_to_string(&note).is_ok_and(|good| good == stamp) {
                return Ok("ok");
            }
            let looked = self.examine(&folder, file, app.uid, Some(&before))?;
            Ok(match looked.map(|l| l.found) {
                None => "missing",
                Some(Found::Good) => {
                    std::fs::write(&note, stamp)?;
                    "ok"
                }
                Some(Found::Damaged) => "damaged",
                Some(Found::Large) => "large",
                Some(Found::Unknown | Found::Foreign) => "unknown",
                Some(Found::Changing) => "changing",
            })
        }))
    }

    /// Only one call at a time writes good copies. `None` when another one still does then.
    /// Waze and everything else each have a lock: who opens Waze does not wait for the others.
    fn turn(&self, lock: &str, until: Instant) -> Option<File> {
        own_folder(self.kept).ok()?;
        let mut open = File::options();
        let options = open.write(true).create(true).truncate(false);
        let lock = options.open(self.kept.join(lock)).ok()?;
        while lock.try_lock().is_err() {
            if Instant::now() >= until {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
        Some(lock)
    }

    fn keep(&self, package: &str) -> Result<String> {
        let Some(app) = self.app(package)? else {
            return Ok("absent\n".to_owned());
        };
        let Some(_turn) = self.turn("lock", Instant::now()) else {
            return Ok("busy\n".to_owned());
        };
        let mut rest = 0;
        let files = app.files.iter().filter(|f| f.kind == Kind::Kept);
        let mut answer = answers(files, |file| {
            let done = self.keep_one(&app, file, Duration::ZERO);
            rest += match &done {
                Ok(("saved", written)) => written / KEEP_PACE,
                Ok(("unknown", _)) | Err(_) => KEEP_BREATH,
                Ok(_) => 0,
            };
            Ok(done?.0)
        });
        if rest > 0 {
            answer.push_str(&format!("rest={rest}\n"));
        }
        Ok(answer)
    }

    /// The note that a file was there since this start of the Pi, and what was seen of it.
    /// In memory: it is forgotten with each start.
    fn seen(&self, group: &Group, name: &str) -> PathBuf {
        self.work.join(format!("{}.{name}.seen", group.key))
    }

    /// The word for one file, and how large its good copy is. A copy that is younger than
    /// `calm` is not replaced: `later`.
    fn keep_one(&self, group: &Group, file: &Known, calm: Duration) -> Result<(&'static str, u64)> {
        let note = self.seen(group, &file.name);
        // One that is gone is for `heal`: it can tell why.
        let folder = group.home.again()?.below(&file.folder)?;
        let live = folder.as_ref().map(|f| f.stamp(&file.file));
        let gone = |stamp: &Stamp| stamp.is_none_or(|(size, _)| size == 0 && file.ours);
        let (Some(folder), Some(live)) = (folder, live.filter(|l| !gone(&l[0]))) else {
            // Of a file that was there since this start of the Pi nothing is left with us:
            // the owner has signed out, or forgotten a phone or a network.
            if file.ours && (file.newest || note.exists()) {
                self.forget(group, file)?;
                there(std::fs::remove_file(&note))?;
            }
            return Ok(("missing", 0));
        };
        let (kept, name) = (self.kept_folder(group)?, format!("{}.db", file.name));
        let seen = std::fs::read_to_string(&note).unwrap_or_default();
        let (aged, seen) = seen.split_once('\n').unwrap_or_default();
        let mut aged = aged == "aged";
        let last = kept.stamp(&name);
        if seen == format!("{live:?} {last:?}") {
            return Ok(("same", 0));
        }
        // The clock of the Pi may jump: a copy from the future is not a young one.
        let age = last[0].and_then(|(_, at)| at?.elapsed().ok());
        if !seen.is_empty() && age.is_some_and(|age| age < calm) {
            return Ok(("later", 0));
        }
        if folder.settled(&file.file) != Some(live) {
            return Ok(("changing", 0));
        }
        // Most files have not changed since an earlier drive. To see that needs no Python.
        if seen.is_empty()
            && self.is_as_copied(group, &folder, file)
            && folder.stamp(&file.file) == live
        {
            own_folder(self.work)?;
            std::fs::write(&note, format!("\n{live:?} {last:?}"))?;
            return Ok(("same", 0));
        }
        let Some(looked) = self.examine(&folder, file, group.uid, Some(&live))? else {
            return Ok(("missing", 0));
        };
        let word = match looked.found {
            Found::Changing => return Ok(("changing", 0)),
            Found::Unknown => return Ok(("unknown", 0)),
            Found::Large => return Ok(("large", 0)),
            Found::Damaged => "damaged",
            Found::Foreign => "foreign",
            // The older copy is from an earlier stay in P, not from some seconds ago.
            Found::Good => {
                let word = self.save(group, &folder, file, &looked, Some(!aged))?;
                aged |= word == "saved";
                word
            }
        };
        let last = kept.stamp(&name);
        let first = if aged { "aged" } else { "" };
        own_folder(self.work)?;
        std::fs::write(&note, format!("{first}\n{live:?} {last:?}"))?;
        Ok((word, last[0].map_or(0, |(size, _)| size)))
    }

    fn heal_one(&self, group: &Group, file: &Known) -> Result<&'static str> {
        let folder = group.home.again()?.below(&file.folder)?;
        if file.kind == Kind::Kept
            && let Some(folder) = &folder
            && self.is_as_copied(group, folder, file)
        {
            return Ok("ok");
        }
        let looked = match &folder {
            Some(folder) => self.examine(folder, file, group.uid, None)?,
            None => None,
        };
        let (Some(folder), Some(looked)) = (folder, looked) else {
            // A power cut or the app itself can take the file away as well.
            if file.kind == Kind::Kept && self.was_cleared(group, file)? {
                self.forget(group, file)?;
            }
            return Ok("missing");
        };
        match (looked.found, file.kind) {
            (Found::Unknown | Found::Changing, _) => return Ok("unknown"),
            (Found::Foreign, _) => return Ok("foreign"),
            (Found::Large, _) => return Ok("large"),
            (Found::Good, Kind::Cache) => return Ok("ok"),
            (Found::Good, Kind::Kept) => {
                return self.save(group, &folder, file, &looked, None);
            }
            (Found::Damaged, _) => {}
        }
        // Read a second time: nothing is changed for a slip.
        let again = self.examine(&folder, file, group.uid, None)?;
        if again.is_none_or(|l| l.found != Found::Damaged) {
            return Ok("unknown");
        }
        if file.kind == Kind::Kept {
            return self.restore(group, &folder, file);
        }
        if (self.runs)(&group.run) {
            return Ok("busy");
        }
        remove_beside(&folder, &file.file)?;
        folder.remove(&file.file)?;
        folder.sync()?;
        Ok("cured")
    }

    /// Whether the file is, byte for byte, the one that was found whole when its copy was
    /// made, and the copy is what it was then. An error is a no: then it is checked.
    fn is_as_copied(&self, group: &Group, folder: &Folder, file: &Known) -> bool {
        let same = || -> Result<bool> {
            let Some(kept) = Folder::open(&self.kept.join(&group.key))? else {
                return Ok(false);
            };
            let Some(noted) = kept.read(&format!("{}.sum", file.name))? else {
                return Ok(false);
            };
            let noted = short(noted)?;
            let mut sum = Sha256::new();
            for beside in ["", "-wal", "-journal"] {
                let name = format!("{}{beside}", file.file);
                if let Some((part, _)) = folder.file_of(&name, group.uid)? {
                    self.read_part(part, beside, MAX_KEPT, &mut sum, |_| Ok(()))?;
                }
            }
            let Some((copy, _)) = kept.file_of(&format!("{}.db", file.name), group.uid)? else {
                return Ok(false);
            };
            Ok(noted == sums(group.uid, &hex(sum), &sum_of(&whole(copy)?)))
        };
        same().unwrap_or(false)
    }

    /// Copies a file and checks the copy. `None` when it is not there.
    ///
    /// `still` is the stamp before, for an app that may write. It is compared right after
    /// the copy: what the app writes during the longer check does no harm to that.
    fn examine(
        &self,
        folder: &Folder,
        file: &Known,
        uid: u32,
        still: Option<&[Stamp; 3]>,
    ) -> Result<Option<Looked>> {
        let Some((live, owner)) = folder.file_of(&file.file, uid)? else {
            return Ok(None);
        };
        let looked = |found, good, sum| {
            let sum = hex(sum);
            Ok(Some(Looked { found, good, sum }))
        };
        let changed = || still.is_some_and(|still| folder.stamp(&file.file) != *still);
        let max = match file.kind {
            Kind::Cache => MAX_CACHE,
            Kind::Kept => MAX_KEPT,
        };
        let mut sum = Sha256::new();
        // Before anything of it is read: a check that breaks off costs as much as a whole one.
        let sizes = folder.stamp(&file.file).into_iter().flatten();
        if sizes.map(|(size, _)| size).any(|size| size > max) {
            return looked(Found::Large, Vec::new(), sum);
        }
        if file.form != Form::Database {
            let mut good = Vec::new();
            self.read_part(live, "", MAX_KEPT, &mut sum, |part| {
                good.extend_from_slice(part);
                Ok(())
            })?;
            if good.is_empty() && file.ours {
                return Ok(None);
            }
            // Android has not finished a change, and takes this one back by itself.
            let before = format!("{}.bak", file.file);
            let open = file.form == Form::Xml && folder.read(&before)?.is_some();
            if open || changed() {
                return looked(Found::Changing, good, sum);
            }
            return looked(look_at(file.form, &good), good, sum);
        }
        let owner = self.checker(owner);
        let bench = self.bench(uid)?;
        self.copy(live, &bench, "", owner, max, &mut sum)?;
        for beside in ["-wal", "-journal"] {
            if let Some((more, _)) = folder.file_of(&format!("{}{beside}", file.file), uid)? {
                self.copy(more, &bench, beside, owner, max, &mut sum)?;
            }
        }
        if changed() {
            return looked(Found::Changing, Vec::new(), sum);
        }
        let keep = file.kind == Kind::Kept;
        let found = self.check(&bench, owner, keep)?;
        if !keep || found != Found::Good {
            return looked(found, Vec::new(), sum);
        }
        let checked = Folder::open(&bench.0)?.context("the copy is gone")?;
        let good = checked.file_of("good.db", owner.uid)?;
        looked(found, whole(good.context("SQLite made no copy")?.0)?, sum)
    }

    /// Whose rights a check has.
    fn checker(&self, owner: Owner) -> Owner {
        match self.nobody {
            Some(nobody) if others::ANDROID_USERS.contains(&owner.uid) => Owner {
                uid: nobody,
                gid: nobody,
                ..owner
            },
            _ => owner,
        }
    }

    /// An empty folder for one check.
    fn bench(&self, uid: u32) -> Result<Bench> {
        own_folder(self.work)?;
        #[cfg(unix)]
        {
            // The user of the app has to get through, and sees no names.
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(self.work, std::fs::Permissions::from_mode(0o711))?;
        }
        let path = self.work.join(format!("{uid}-{}", std::process::id()));
        // One that was killed may have left it.
        let _ = std::fs::remove_dir_all(&path);
        own_folder(&path)?;
        Ok(Bench(path))
    }

    /// Reads a file to its end, in parts and into its sum.
    fn read_part(
        &self,
        from: File,
        name: &str,
        max: u64,
        sum: &mut Sha256,
        mut take: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        sum.update(format!("{name} {}\n", from.metadata()?.len()));
        let mut from = from.take(max + 1);
        let (mut part, mut size) = (vec![0; 1 << 18], 0);
        loop {
            let read = from.read(&mut part)?;
            if read == 0 {
                return Ok(());
            }
            size += read as u64;
            if size > max || Instant::now() >= self.until {
                bail!("too large to check");
            }
            sum.update(&part[..read]);
            take(&part[..read])?;
        }
    }

    fn copy(
        &self,
        from: File,
        bench: &Bench,
        beside: &str,
        owner: Owner,
        max: u64,
        sum: &mut Sha256,
    ) -> Result<()> {
        let mut to = File::create_new(bench.0.join(format!("x.db{beside}")))?;
        self.read_part(from, beside, max, sum, |part| Ok(to.write_all(part)?))?;
        Ok(owner.alone().give(&to)?)
    }

    /// Checks `x.db` in this folder, and with `keep` makes a clean copy of it there.
    fn check(&self, bench: &Bench, owner: Owner, keep: bool) -> Result<Found> {
        let word = self.ask(bench, owner, if keep { "copy" } else { "check" })?;
        Ok(found(&word))
    }

    /// Runs [`CHECK`] in this folder.
    fn ask(&self, bench: &Bench, owner: Owner, what: &str) -> Result<String> {
        let left = self.until.saturating_duration_since(Instant::now());
        // It stops by itself before it is killed.
        let left = left.min(SHELL_DEADLINE);
        let mut command = Command::new(self.python);
        command.args(["-I", "-S", "-B", "-c", CHECK]);
        command.arg(format!("{:.1}", (left.as_secs_f64() - 1.0).max(0.1)));
        command.arg(what);
        command.current_dir(&bench.0);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            command.env_clear().envs(super::WAYDROID_ENV);
            std::os::unix::fs::chown(&bench.0, Some(owner.uid), Some(owner.gid))?;
            command.uid(owner.uid).gid(owner.gid);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = owner;
        let out = run_script(command, "", self.until).context("the check did not run")?;
        Ok(out.stdout.trim().to_owned())
    }

    /// Whether a good copy is still whole.
    fn is_whole(&self, form: Form, bytes: &[u8], owner: Owner) -> Result<Found> {
        if form != Form::Database {
            return Ok(look_at(form, bytes));
        }
        let owner = self.checker(owner);
        let bench = self.bench(owner.uid)?;
        fill(&bench, "x.db", bytes, owner)?;
        self.check(&bench, owner, false)
    }

    /// Whether `new` may take the place of `old`: `ok`, `poorer` when much is gone in it,
    /// or `damaged`.
    fn compare(&self, form: Form, new: &[u8], old: &[u8], owner: Owner) -> Result<String> {
        if form != Form::Database {
            let word = match (look_at(form, new), look_at(form, old)) {
                (Found::Good, Found::Good) if 2 * new.len() < old.len() => "poorer",
                (Found::Good, _) => "ok",
                _ => "damaged",
            };
            return Ok(word.to_owned());
        }
        let owner = self.checker(owner);
        let bench = self.bench(owner.uid)?;
        fill(&bench, "x.db", new, owner)?;
        fill(&bench, "old.db", old, owner)?;
        self.ask(&bench, owner, "compare")
    }

    fn kept_folder(&self, group: &Group) -> Result<Folder> {
        own_folder(self.kept)?;
        let path = self.kept.join(&group.key);
        own_folder(&path)?;
        Folder::open(&path)?.context("no folder for the good copies")
    }

    /// The owner cleared the app, or it was installed anew: his data does not stay behind
    /// with us. A missing file alone does not say that.
    fn was_cleared(&self, group: &Group, file: &Known) -> Result<bool> {
        let is_app = matches!(group.run, Run::User(_));
        let names = group.home.names()?;
        if is_app && names.iter().all(|n| CLEARED.contains(&n.as_str())) {
            return Ok(true);
        }
        let Some(kept) = Folder::open(&self.kept.join(&group.key))? else {
            return Ok(false);
        };
        Ok(match kept.read(&format!("{}.db", file.name))? {
            Some(copy) => Owner::of(&copy.metadata()?).uid != group.uid,
            None => false,
        })
    }

    fn forget(&self, group: &Group, file: &Known) -> Result<()> {
        if let Some(kept) = Folder::open(&self.kept.join(&group.key))? {
            for end in ["db", "old.db", "broken", "sum"] {
                let name = format!("{}.{end}", file.name);
                kept.remove(&name)?;
                // A power cut in the middle of `put` leaves this one.
                kept.remove(&format!("{name}.fpl-new"))?;
            }
        }
        Ok(())
    }

    /// Keeps the checked copy: `saved`, or `ok` when it is there already, because the card
    /// is not written for nothing.
    ///
    /// `parked` is set while the app may run, and says whether the last copy may become the
    /// older one. A file that has lost much since then is `poorer` and not taken: the next
    /// start does that, and keeps the richer one as the older copy.
    fn save(
        &self,
        group: &Group,
        live: &Folder,
        file: &Known,
        looked: &Looked,
        parked: Option<bool>,
    ) -> Result<&'static str> {
        let Some((_, owner)) = live.file_of(&file.file, group.uid)? else {
            return Ok("missing");
        };
        let good = &looked.good;
        let (kept, name) = (self.kept_folder(group)?, format!("{}.db", file.name));
        if let Some(last) = kept.read(&name)? {
            let of = Owner::of(&last.metadata()?);
            let last = whole(last)?;
            if of == owner && last == *good {
                note_sums(&kept, group, file, looked);
                return Ok("ok");
            }
            if of.uid != group.uid {
                // Of an app that was there before this one.
                self.forget(group, file)?;
            } else if last != *good {
                if parked.is_some() && !file.newest {
                    match self.compare(file.form, good, &last, owner)?.as_str() {
                        "ok" => {}
                        "poorer" => return Ok("poorer"),
                        _ => bail!("the copies could not be compared"),
                    }
                }
                let small = last.len() as u64 <= MAX_OLDER;
                let age = (file.older || small) && !file.newest && parked != Some(false);
                if age && self.may_age(&kept, file, &last, of)? {
                    kept.put(&format!("{}.old.db", file.name), &last, of)?;
                }
            }
        }
        kept.put(&name, good, owner)?;
        note_sums(&kept, group, file, looked);
        Ok("saved")
    }

    /// Whether the last copy becomes the older one. Not when the card has damaged it, and
    /// not when the older one has more in it: an app that lost its file makes a new one
    /// without the sign-in, and that is as whole as the old one was. An error keeps both.
    fn may_age(&self, kept: &Folder, file: &Known, last: &[u8], owner: Owner) -> Result<bool> {
        let older = kept.file_of(&format!("{}.old.db", file.name), owner.uid);
        let older = older.ok().flatten().map(|(f, _)| whole(f)).transpose()?;
        if let Some(older) = older {
            return match self.compare(file.form, last, &older, owner)?.as_str() {
                "ok" => Ok(true),
                "poorer" | "damaged" | "empty" => Ok(false),
                _ => bail!("the copies could not be compared"),
            };
        }
        match self.is_whole(file.form, last, owner)? {
            Found::Good => Ok(true),
            Found::Damaged => Ok(false),
            Found::Unknown | Found::Changing | Found::Foreign | Found::Large => {
                bail!("the last copy could not be checked")
            }
        }
    }

    /// Puts the last good copy back, or the older one. The damaged file is kept beside it, once.
    fn restore(&self, group: &Group, live: &Folder, file: &Known) -> Result<&'static str> {
        let (kept, name) = (self.kept_folder(group)?, format!("{}.db", file.name));
        let mut whole_one = None;
        for name in [name, format!("{}.old.db", file.name)] {
            // Nothing old comes back into an app that was installed anew: its user is
            // another.
            let Ok(Some((good, owner))) = kept.file_of(&name, group.uid) else {
                continue;
            };
            let good = whole(good)?;
            // The card may have damaged the copy as well.
            match self.is_whole(file.form, &good, owner)? {
                Found::Good => {
                    whole_one = Some((good, owner));
                    break;
                }
                Found::Damaged => {}
                // The older one is not taken because there was no time.
                Found::Unknown | Found::Changing | Found::Foreign | Found::Large => {
                    return Ok("unknown");
                }
            }
        }
        let Some((good, owner)) = whole_one else {
            return Ok("damaged");
        };
        if !file.newest
            && let Some((bad, _)) = live.file_of(&file.file, group.uid)?
        {
            // Without it the cure is still right.
            let name = format!("{}.broken", file.name);
            let _ = whole(bad).and_then(|bad| kept.put(&name, &bad, owner.alone()));
        }
        // The slow part comes first, so that the damaged file is without its -journal for
        // a moment only: without it a cut could leave one that looks whole and is not.
        let new = live.lay(&file.file, &good, owner)?;
        if (self.runs)(&group.run) {
            live.remove(&new)?;
            return Ok("busy");
        }
        // They belong to the damaged file: SQLite would write them into the good one.
        if file.form == Form::Database {
            remove_beside(live, &file.file)?;
        }
        live.swap(&new, &file.file)?;
        Ok("restored")
    }
}

/// What stands beside a good copy: whose file it is, its sum and that of the copy.
fn sums(uid: u32, live: &str, copy: &str) -> String {
    format!("{uid} {live} {copy}\n")
}

/// Not waited for, and no error is told: a note that is cut off or missing only means that
/// the file is checked in full.
fn note_sums(kept: &Folder, group: &Group, file: &Known, looked: &Looked) {
    let name = format!("{}.sum", file.name);
    let text = sums(group.uid, &looked.sum, &sum_of(&looked.good));
    let old = kept.read(&name).ok().flatten().map(short);
    if old.is_some_and(|old| old.is_ok_and(|old| old == text)) {
        return;
    }
    if kept.remove(&name).is_ok()
        && let Ok(mut file) = kept.create(&name)
    {
        let _ = file.write_all(text.as_bytes());
    }
}

fn short(file: File) -> Result<String> {
    let mut text = String::new();
    file.take(1000).read_to_string(&mut text)?;
    Ok(text)
}

/// On the card before the database itself goes: a new one must not find the `-wal` of the
/// old one. A cut in between leaves the damaged file, for the next time.
fn remove_beside(folder: &Folder, file: &str) -> Result<()> {
    for beside in BESIDE {
        folder.remove(&format!("{file}{beside}"))?;
    }
    Ok(folder.sync()?)
}

/// Puts bytes into the folder of a check, for the user of the app.
fn fill(bench: &Bench, name: &str, bytes: &[u8], owner: Owner) -> Result<()> {
    let mut file = File::create_new(bench.0.join(name))?;
    file.write_all(bytes)?;
    Ok(owner.alone().give(&file)?)
}

fn whole(file: File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX_KEPT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_KEPT {
        bail!("too large to keep");
    }
    Ok(bytes)
}

/// One line for each file. One that fails does not keep the others from it.
fn answers<'k>(
    files: impl IntoIterator<Item = &'k Known>,
    mut one: impl FnMut(&'k Known) -> Result<&'static str>,
) -> String {
    let mut answer = String::new();
    for file in files {
        let word = one(file).unwrap_or_else(|e| {
            eprintln!("carlink-intent: {}: {e:#}", file.name);
            "unknown"
        });
        answer.push_str(&format!("{}={word}\n", file.name));
    }
    answer
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
