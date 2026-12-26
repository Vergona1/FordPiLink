//! With the real SQLite of a Python on this computer. Without one these tests cannot
//! say anything, and say so.

use super::*;
use std::cell::Cell;

const APP: &str = WAZE_PACKAGE;
const TILES: &str = "waze/maps/tiles_nt.db";
const USER: &str = "user.db";

thread_local! {
    /// So many changes on the card are still made. Then the power is gone.
    static POWER: Cell<Option<u32>> = const { Cell::new(None) };
}

pub(super) fn may_go_on() -> std::io::Result<()> {
    match POWER.get() {
        None => Ok(()),
        Some(0) => Err(std::io::Error::other("the power is gone")),
        Some(left) => {
            POWER.set(Some(left - 1));
            Ok(())
        }
    }
}

/// Runs `work` with the power cut before its change number `steps`. `true` when it went.
pub(super) fn cut_after(steps: u32, work: impl FnOnce()) -> bool {
    POWER.set(Some(steps));
    work();
    POWER.replace(None) == Some(0)
}

/// What nobody has waited for may be anything after a cut.
pub(super) fn spoil(folder: &Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = path.to_string_lossy().into_owned();
        if path.is_dir() {
            spoil(&path);
        } else if name.ends_with(".fpl-new") || name.ends_with(".sum") {
            std::fs::write(&path, [0; 700]).unwrap();
        }
    }
}

pub(super) fn python() -> Option<&'static str> {
    let has = |name: &&str| {
        let mut ask = Command::new(name);
        ask.args(["-c", "import sqlite3; sqlite3.Connection.backup"]);
        ask.output().is_ok_and(|o| o.status.success())
    };
    let found = ["python3", "python"].into_iter().find(has);
    if found.is_none() {
        eprintln!("NOT TESTED: there is no Python with SQLite here");
    }
    found
}

struct Phone {
    dir: tempfile::TempDir,
    python: &'static str,
    /// So many looks still see the app run.
    runs: Cell<u32>,
}

impl Phone {
    fn new() -> Option<Self> {
        let python = python()?;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data").join(APP).join("waze/maps")).unwrap();
        let runs = Cell::new(0);
        Some(Self { dir, python, runs })
    }

    fn at(&self, file: &str) -> PathBuf {
        self.dir.path().join("data").join(APP).join(file)
    }

    fn kept(&self, file: &str) -> PathBuf {
        self.dir.path().join("kept").join(APP).join(file)
    }

    fn with<T>(&self, work: impl FnOnce(&Places<'_>) -> T) -> T {
        let runs = |_: &Run| {
            let left = self.runs.get();
            self.runs.set(left.saturating_sub(1));
            left > 0
        };
        let own = Owner::of(&std::fs::metadata(self.dir.path()).unwrap()).uid;
        work(&Places {
            apps: (self.dir.path(), &["data"]),
            kept: &self.dir.path().join("kept"),
            work: &self.dir.path().join("work"),
            python: self.python,
            users: own..=own,
            runs: &runs,
            nobody: None,
            until: Instant::now() + Duration::from_secs(30),
        })
    }

    /// The word for one file.
    fn heal(&self, name: &str) -> String {
        word(&self.with(|p| p.heal(APP)).unwrap(), name)
    }

    fn look(&self) -> String {
        word(&self.with(|p| p.look(APP)).unwrap(), "tiles")
    }

    /// The word for the sign-in file, while the app runs.
    fn keep(&self) -> String {
        self.runs.set(u32::MAX);
        let answer = self.with(|p| p.keep(APP)).unwrap();
        self.runs.set(0);
        word(&answer, "user")
    }

    fn sql(&self, file: &str, script: &str) {
        let code = "import sqlite3, os, sys\n\
                    c = sqlite3.connect(sys.argv[1], isolation_level=None)\n\
                    exec(sys.argv[2])";
        let mut run = Command::new(self.python);
        run.args(["-c", code]).arg(self.at(file)).arg(script);
        let out = run.output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{said}");
    }

    /// A database of about 400 pages, as SQLite closes it.
    fn make(&self, file: &str) -> Vec<u8> {
        let _ = std::fs::remove_file(self.at(file));
        self.sql(
            file,
            "c.execute('create table t(id integer primary key, b blob)')\n\
             c.execute('create index i on t(b)')\n\
             c.execute('begin')\n\
             c.executemany('insert into t(b) values(?)', [(bytes([n % 251]) * 700,) for n in range(1000)])\n\
             c.execute('commit')\n\
             c.close()",
        );
        std::fs::read(self.at(file)).unwrap()
    }
}

fn word(answer: &str, name: &str) -> String {
    let mut lines = answer.lines().filter_map(|l| l.split_once('='));
    let word = lines.find_map(|(n, w)| (n == name).then(|| w.to_owned()));
    word.unwrap_or_else(|| answer.trim().to_owned())
}

/// What a power cut and a bad card leave of a file.
fn damages(good: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    let half = good.len() / 2;
    let flipped = |at: usize| {
        let mut bytes = good.to_vec();
        bytes[at] ^= 0x40;
        bytes
    };
    let mut hole = good.to_vec();
    hole[8192..8192 + 65536].fill(0);
    vec![
        ("nothing left", Vec::new()),
        ("only its beginning", good[..50].to_vec()),
        ("cut between two pages", good[..half / 4096 * 4096].to_vec()),
        (
            "cut inside a page",
            good[..half / 4096 * 4096 + 100].to_vec(),
        ),
        ("only zeros", vec![0; good.len()]),
        ("a hole of zeros", hole),
        ("a bit of the name", flipped(1)),
        ("a bit of the page size", flipped(16)),
        ("a bit of the first table", flipped(100)),
        ("a bit of the head of a page", flipped(4096 * 5)),
        ("a bit of the list of cells", flipped(4096 * 5 + 9)),
    ]
}

#[test]
fn a_damaged_cache_goes_and_a_good_one_stays() {
    let Some(phone) = Phone::new() else { return };
    let good = phone.make(TILES);
    assert_eq!(phone.heal("tiles"), "ok");
    assert_eq!(std::fs::read(phone.at(TILES)).unwrap(), good);
    for (what, bad) in damages(&good) {
        std::fs::write(phone.at(TILES), &bad).unwrap();
        for beside in BESIDE {
            std::fs::write(phone.at(&format!("{TILES}{beside}")), b"old").unwrap();
        }
        assert_eq!(phone.look(), "damaged", "{what}");
        assert_eq!(std::fs::read(phone.at(TILES)).unwrap(), bad, "only looked");
        assert_eq!(phone.heal("tiles"), "cured", "{what}");
        let left = std::fs::read_dir(phone.at("waze/maps")).unwrap().count();
        assert_eq!(left, 0, "{what}: nothing may wait for the new file");
        assert_eq!(phone.heal("tiles"), "missing");
    }
    // Nothing of the checks stays behind.
    let work = std::fs::read_dir(phone.dir.path().join("work")).unwrap();
    assert_eq!(work.count(), 0);
}

#[test]
fn a_file_with_a_sign_in_comes_back_and_is_never_just_removed() {
    let Some(phone) = Phone::new() else { return };
    let good = phone.make(USER);
    // Without a good copy it stays as it is.
    std::fs::write(phone.at(USER), &good[..5000]).unwrap();
    assert_eq!(phone.heal("user"), "damaged");
    assert_eq!(std::fs::read(phone.at(USER)).unwrap(), &good[..5000]);

    std::fs::write(phone.at(USER), &good).unwrap();
    assert_eq!(phone.heal("user"), "saved");
    assert_eq!(phone.heal("user"), "ok", "it is written once");
    let copy = std::fs::read(phone.kept("user.db")).unwrap();
    for (what, bad) in damages(&good) {
        std::fs::write(phone.at(USER), &bad).unwrap();
        std::fs::write(phone.at("user.db-wal"), b"old").unwrap();
        assert_eq!(phone.heal("user"), "restored", "{what}");
        assert_eq!(std::fs::read(phone.at(USER)).unwrap(), copy, "{what}");
        assert!(!phone.at("user.db-wal").exists());
        assert!(!phone.at("user.db.fpl-new").exists());
        assert_eq!(std::fs::read(phone.kept("user.broken")).unwrap(), bad);
        assert_eq!(phone.heal("user"), "ok", "{what}");
    }
    // A damaged copy is not put back.
    std::fs::write(phone.at(USER), &good[..5000]).unwrap();
    std::fs::write(phone.kept("user.db"), &copy[..9000]).unwrap();
    assert_eq!(phone.heal("user"), "damaged");
    assert_eq!(std::fs::read(phone.at(USER)).unwrap(), &good[..5000]);
    // The older one is, when there is one.
    std::fs::write(phone.kept("user.old.db"), &copy).unwrap();
    assert_eq!(phone.heal("user"), "restored");
    assert_eq!(std::fs::read(phone.at(USER)).unwrap(), copy);
}

#[test]
fn a_file_that_is_gone_takes_no_good_copy_with_it() {
    let Some(phone) = Phone::new() else { return };
    phone.make(USER);
    assert_eq!(phone.heal("user"), "saved");
    let copy = std::fs::read(phone.kept("user.db")).unwrap();
    std::fs::write(phone.kept("user.old.db"), &copy).unwrap();
    // And another one left half of a copy.
    std::fs::write(phone.kept("user.db.fpl-new"), &copy[..5000]).unwrap();
    // A power cut took it. The rest of the app is there.
    std::fs::remove_file(phone.at(USER)).unwrap();
    assert_eq!(phone.heal("user"), "missing");
    assert_eq!(std::fs::read(phone.kept("user.db")).unwrap(), copy);
    assert!(!phone.at(USER).exists(), "it is not proven to be damaged");
    // The owner cleared the app: nothing of him stays with us.
    std::fs::remove_dir_all(phone.at("waze")).unwrap();
    std::fs::create_dir(phone.at("cache")).unwrap();
    assert_eq!(phone.heal("user"), "missing");
    let left = std::fs::read_dir(phone.kept("")).unwrap().count();
    assert_eq!(left, 0);
}

#[test]
fn a_new_empty_file_of_the_app_does_not_replace_the_older_copy() {
    let Some(phone) = Phone::new() else { return };
    let older = || std::fs::read(phone.kept("user.old.db"));
    let last = || std::fs::read(phone.kept("user.db")).unwrap();
    let count = |rows: u32| {
        let name = phone.kept("user.old.db");
        std::fs::copy(name, phone.at("look.db")).unwrap();
        let ask = "select count(*) from t";
        let sql = format!("assert c.execute('{ask}').fetchone()[0] == {rows}");
        phone.sql("look.db", &sql);
    };
    phone.make(USER);
    assert_eq!(phone.heal("user"), "saved");
    let rich = last();
    assert!(older().is_err());
    // Android has deleted the file, and the app made a new one with the same tables.
    let empty = "c.execute('create table t(id integer primary key, b blob)')\nc.close()";
    std::fs::remove_file(phone.at(USER)).unwrap();
    phone.sql(USER, empty);
    assert_eq!(phone.heal("user"), "saved");
    assert_eq!(older().unwrap(), rich);
    // And uses it, start after start.
    for _ in 0..3 {
        phone.sql(USER, "c.execute('insert into t(b) values(1)')\nc.close()");
        assert_eq!(phone.heal("user"), "saved");
        assert_eq!(older().unwrap(), rich);
    }
    // Another table alone does not make it whole again.
    phone.sql(USER, "c.execute('create table u(a)')\nc.close()");
    assert_eq!(phone.heal("user"), "saved");
    assert_eq!(older().unwrap(), rich);
    // A file that has as much in it as before does follow, one start later.
    phone.make(USER);
    phone.sql(USER, "c.execute('delete from t where id = 1')\nc.close()");
    assert_eq!(phone.heal("user"), "saved");
    assert_eq!(older().unwrap(), rich);
    phone.sql(USER, "c.execute('delete from t where id = 2')\nc.close()");
    assert_eq!(phone.heal("user"), "saved");
    count(999);
    // A copy that the card has damaged does not become the older one.
    let before = older().unwrap();
    let broken = &last()[..9000];
    std::fs::write(phone.kept("user.db"), broken).unwrap();
    assert_eq!(phone.heal("user"), "saved");
    assert_eq!(older().unwrap(), before);
}

#[test]
fn in_p_the_copy_follows_each_change_while_the_app_runs() {
    let Some(phone) = Phone::new() else { return };
    let last = || std::fs::read(phone.kept("user.db")).unwrap();
    let older = || std::fs::read(phone.kept("user.old.db"));
    let change = |n: u32| {
        let sql = format!("c.execute('delete from t where id = {n}')\nc.close()");
        phone.sql(USER, &sql);
        std::fs::read(phone.at(USER)).unwrap()
    };
    phone.make(USER);
    assert_eq!(phone.heal("user"), "saved");
    let start = last();
    assert_eq!(phone.keep(), "ok", "it is there from the start");
    assert_eq!(phone.keep(), "same");
    let live = change(1);
    assert_eq!(phone.keep(), "saved");
    assert_eq!(std::fs::read(phone.at(USER)).unwrap(), live, "only copied");
    assert_ne!(last(), start);
    assert_eq!(phone.keep(), "same", "nothing is written for nothing");
    // The older one stays the one of the start, however often the file changes.
    for n in 2..5 {
        change(n);
        assert_eq!(phone.keep(), "saved");
        assert_eq!(older().unwrap(), start);
    }
    // A copy that went away is made again.
    std::fs::remove_file(phone.kept("user.db")).unwrap();
    assert_eq!(phone.keep(), "saved");
    // It is what comes back after a cut.
    let kept = last();
    std::fs::write(phone.at(USER), &kept[..9000]).unwrap();
    assert_eq!(phone.keep(), "damaged");
    assert_eq!(last(), kept);
    assert_eq!(phone.heal("user"), "restored");
    assert_eq!(std::fs::read(phone.at(USER)).unwrap(), kept);
}

#[test]
fn in_p_a_file_that_lost_its_content_replaces_nothing() {
    let Some(phone) = Phone::new() else { return };
    phone.make(USER);
    assert_eq!(phone.keep(), "saved");
    let rich = std::fs::read(phone.kept("user.db")).unwrap();
    std::fs::remove_file(phone.at(USER)).unwrap();
    assert_eq!(phone.keep(), "missing");
    phone.sql(
        USER,
        "c.execute('create table t(id integer primary key, b blob)')\nc.close()",
    );
    assert_eq!(phone.keep(), "poorer");
    assert_eq!(phone.keep(), "same");
    assert_eq!(std::fs::read(phone.kept("user.db")).unwrap(), rich);
    // The next start takes it, and the richer one becomes the older one.
    assert_eq!(phone.heal("user"), "saved");
    assert_eq!(std::fs::read(phone.kept("user.old.db")).unwrap(), rich);
}

#[test]
fn in_p_what_a_running_app_has_not_finished_is_not_in_the_copy() {
    let Some(phone) = Phone::new() else { return };
    for mode in ["wal", "delete"] {
        phone.make(USER);
        let _ = std::fs::remove_file(phone.kept("user.db"));
        // The app holds the file open, in the middle of a change.
        let code = "import sqlite3, sys\n\
                    c = sqlite3.connect(sys.argv[1], isolation_level=None)\n\
                    c.execute('pragma journal_mode=' + sys.argv[2])\n\
                    c.execute('insert into t(b) values(1)')\n\
                    c.execute('pragma cache_size=2')\n\
                    c.execute('begin')\n\
                    c.execute('update t set b = zeroblob(900)')\n\
                    print('open', flush=True)\n\
                    sys.stdin.read()";
        let mut app = Command::new(phone.python);
        app.args(["-c", code]).arg(phone.at(USER)).arg(mode);
        app.stdin(std::process::Stdio::piped());
        app.stdout(std::process::Stdio::piped());
        let mut app = app.spawn().unwrap();
        let mut said = [0; 4];
        let mut stdout = app.stdout.take().unwrap();
        stdout.read_exact(&mut said).unwrap();
        let word = phone.keep();
        drop(app.stdin.take());
        app.wait().unwrap();
        assert_eq!(word, "saved", "{mode}");
        std::fs::copy(phone.kept("user.db"), phone.at("look.db")).unwrap();
        phone.sql(
            "look.db",
            "assert c.execute('select count(*) from t').fetchone()[0] == 1001\n\
             assert c.execute('select count(*) from t where length(b) = 900').fetchone()[0] == 0",
        );
    }
}

#[test]
fn what_the_app_writes_after_the_copy_does_not_spoil_it() {
    let Some(phone) = Phone::new() else { return };
    phone.make(USER);
    let files = files_of(APP);
    let user = files.iter().find(|f| f.name == "user").unwrap();
    phone.with(|p| {
        let Group { home: app, uid, .. } = p.app(APP).unwrap().unwrap();
        let before = app.settled(USER).unwrap();
        // The check itself fails here, and only a copy that is of use gets to it.
        let blind = Places {
            python: "no-such-python",
            users: p.users.clone(),
            ..*p
        };
        assert!(blind.examine(&app, user, uid, Some(&before)).is_err());
        phone.sql(USER, "c.execute('delete from t where id = 1')\nc.close()");
        let looked = blind.examine(&app, user, uid, Some(&before)).unwrap();
        assert_eq!(looked.unwrap().found, Found::Changing);
    });
}

#[test]
fn no_copy_begins_while_the_app_writes() {
    let Some(phone) = Phone::new() else { return };
    phone.make(USER);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let (path, order) = (phone.at(USER), std::sync::atomic::Ordering::SeqCst);
    let folder = Folder::open(path.parent().unwrap()).unwrap().unwrap();
    thread::scope(|s| {
        let (started, wait) = std::sync::mpsc::channel();
        let (stop, path) = (&stop, &path);
        s.spawn(move || {
            let mut file = File::options().append(true).open(path).unwrap();
            while !stop.load(order) {
                file.write_all(b"more").unwrap();
                let _ = started.send(());
            }
        });
        wait.recv().unwrap();
        let settled = folder.settled(USER);
        stop.store(true, order);
        assert_eq!(settled, None);
    });
    assert!(folder.settled(USER).is_some());
}

#[test]
fn only_one_call_at_a_time_makes_copies_and_a_large_one_asks_for_a_rest() {
    let Some(phone) = Phone::new() else { return };
    phone.make(USER);
    let turn = phone.with(|p| p.turn("lock", Instant::now()));
    assert!(turn.is_some());
    assert_eq!(phone.keep(), "busy");
    drop(turn);
    let answer = phone.with(|p| p.keep(APP)).unwrap();
    let size = std::fs::metadata(phone.kept("user.db")).unwrap().len();
    assert!(size > KEEP_PACE);
    assert_eq!(word(&answer, "rest"), (size / KEEP_PACE).to_string());
    assert_eq!(word(&answer, "config"), "missing");
    assert!(!answer.contains("tiles"), "a cache is not kept");
}

#[test]
fn a_file_that_an_update_has_encrypted_keeps_its_place() {
    let Some(phone) = Phone::new() else { return };
    phone.make(USER);
    assert_eq!(phone.heal("user"), "saved");
    // Its first page is as good as chance, and so is all the rest.
    let encrypted: Vec<u8> = (0..40_960u32)
        .map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    std::fs::write(phone.at(USER), &encrypted).unwrap();
    assert_eq!(phone.keep(), "foreign");
    assert_eq!(phone.keep(), "same", "it is asked once for each change");
    assert_eq!(phone.heal("user"), "foreign");
    assert_eq!(std::fs::read(phone.at(USER)).unwrap(), encrypted);
    // A table that only a newer SQLite understands.
    std::fs::remove_file(phone.at(USER)).unwrap();
    phone.sql(
        USER,
        "c.execute('create table t(a, b)')\n\
         c.execute('pragma writable_schema=on')\n\
         c.execute(\"update sqlite_master set sql='create table t(a, b) newer'\")\n\
         c.close()",
    );
    let newer = std::fs::read(phone.at(USER)).unwrap();
    assert_eq!(phone.heal("user"), "foreign");
    assert_eq!(std::fs::read(phone.at(USER)).unwrap(), newer);
}

/// Records what the check can and cannot see: one page of 4 KB that never got to the card.
#[test]
fn a_lost_page_is_found_unless_it_only_holds_the_end_of_a_value() {
    const PAGE: usize = 4096;
    let Some(phone) = Phone::new() else { return };
    // Each value has a page of the tree, and two more of its own.
    phone.sql(
        TILES,
        "c.execute('create table t(id integer primary key, b blob)')\n\
         c.executemany('insert into t(b) values(?)', [(b'x' * 10000,) for n in range(50)])\n\
         c.close()",
    );
    let good = std::fs::read(phone.at(TILES)).unwrap();
    let last = |p: &[u8]| p[..4] == [0; 4] && p[4..].iter().all(|b| *b == b'x');
    let middle = |p: &[u8]| p[..4] != [0; 4] && p[4..].iter().all(|b| *b == b'x');
    let leaf = |p: &[u8]| p[0] == 13;
    type Is<'a> = &'a dyn Fn(&[u8]) -> bool;
    let kinds: [(&str, Is<'_>, &str); 3] = [
        ("a page of the tree", &leaf, "damaged"),
        ("the middle of a value", &middle, "damaged"),
        // A limit and no wish: when this changes, change the docs.
        ("the end of a value", &last, "ok"),
    ];
    for (what, is, word) in kinds {
        let pages = good.chunks(PAGE).enumerate().skip(1);
        let mut pages = pages.filter(|(_, p)| is(p)).map(|(n, _)| n);
        for n in [pages.next().expect(what), pages.next_back().expect(what)] {
            let mut bad = good.clone();
            bad[n * PAGE..][..PAGE].fill(0);
            std::fs::write(phone.at(TILES), bad).unwrap();
            assert_eq!(phone.look(), word, "{what}, page {n}");
        }
    }
}

#[test]
fn what_the_power_cut_left_open_is_no_damage() {
    let Some(phone) = Phone::new() else { return };
    // The app ends in the middle of its work: once with a -wal, once with a -journal.
    let work = "c.execute('update t set b = zeroblob(900)')\n";
    for (mode, end) in [
        ("wal", ""),
        ("delete", "c.execute('pragma cache_size=2')\n"),
    ] {
        phone.make(USER);
        let script = format!(
            "c.execute('pragma journal_mode={mode}')\n{end}\
             c.execute('insert into t(b) values(1)')\nc.execute('begin')\n{work}os._exit(0)"
        );
        phone.sql(USER, &script);
        let beside = phone.at(if mode == "wal" {
            "user.db-wal"
        } else {
            "user.db-journal"
        });
        assert!(std::fs::metadata(&beside).unwrap().len() > 0, "{mode}");
        let (live, more) = (std::fs::read(phone.at(USER)), std::fs::read(&beside));
        assert_eq!(phone.heal("user"), "saved", "{mode}");
        // The app finishes it by itself: its own files are as they were.
        assert_eq!(std::fs::read(phone.at(USER)).unwrap(), live.unwrap());
        assert_eq!(std::fs::read(&beside).unwrap(), more.unwrap());
        // The copy is whole without them, and has what was finished, and no more.
        std::fs::copy(phone.kept("user.db"), phone.at("look.db")).unwrap();
        phone.sql(
            "look.db",
            "assert c.execute('select count(*) from t').fetchone()[0] == 1001\n\
             assert c.execute('select count(*) from t where length(b) = 900').fetchone()[0] == 0",
        );
        std::fs::remove_file(&beside).unwrap();
    }
}

#[test]
fn an_app_that_runs_is_left_alone() {
    let Some(phone) = Phone::new() else { return };
    let good = phone.make(TILES);
    std::fs::write(phone.at(TILES), &good[..9000]).unwrap();
    phone.runs.set(u32::MAX);
    assert_eq!(phone.heal("tiles"), "busy");
    assert!(phone.at(TILES).exists());
    // It was stopped a moment ago.
    phone.runs.set(3);
    assert_eq!(phone.heal("tiles"), "cured");
}

#[test]
fn a_file_that_is_too_large_is_not_copied_at_all() {
    let Some(phone) = Phone::new() else { return };
    // Mostly a hole, so it takes no room here.
    let file = File::create(phone.at(TILES)).unwrap();
    file.set_len(MAX_CACHE + 1).unwrap();
    drop(file);
    let began = Instant::now();
    assert_eq!(phone.heal("tiles"), "large");
    assert_eq!(phone.look(), "large");
    assert!(began.elapsed() < Duration::from_secs(2));
    assert!(phone.at(TILES).exists());
}

#[test]
fn a_map_that_has_not_changed_is_not_checked_again() {
    let Some(phone) = Phone::new() else { return };
    let good = phone.make(TILES);
    let blind = |p: &Places<'_>| {
        let places = Places {
            python: "no-such-python",
            users: p.users.clone(),
            ..*p
        };
        word(&places.look(APP).unwrap(), "tiles")
    };
    assert_eq!(phone.with(blind), "unknown");
    assert_eq!(phone.look(), "ok");
    assert_eq!(phone.with(blind), "ok", "nothing was checked");
    std::fs::write(phone.at(TILES), &good[..9000]).unwrap();
    assert_eq!(phone.look(), "damaged");
    assert_eq!(phone.look(), "damaged");
}

#[test]
fn what_is_not_clear_changes_nothing() {
    let Some(phone) = Phone::new() else { return };
    std::fs::write(phone.at(TILES), b"damaged").unwrap();
    let blind = |p: &Places<'_>, python: &'static str, until: Instant| {
        let places = Places {
            python,
            until,
            users: p.users.clone(),
            ..*p
        };
        word(&places.heal(APP).unwrap(), "tiles")
    };
    let later = Instant::now() + Duration::from_secs(30);
    let no_python = phone.with(|p| blind(p, "no-such-python", later));
    assert_eq!(no_python, "unknown");
    let no_time = phone.with(|p| blind(p, phone.python, Instant::now()));
    assert_eq!(no_time, "unknown");
    assert!(phone.at(TILES).exists());
    for (said, means) in [
        ("ok\r\n", Found::Good),
        ("empty\n", Found::Damaged),
        ("unknown\n", Found::Unknown),
        ("", Found::Unknown),
    ] {
        assert_eq!(found(said), means);
    }
    // A user that is no app of Android, or no such app at all.
    let other = |p: &Places<'_>| {
        let places = Places {
            users: u32::MAX..=u32::MAX,
            ..*p
        };
        places.heal(APP).is_err()
    };
    assert!(phone.with(other));
    assert_eq!(phone.with(|p| p.heal("org.none")).unwrap(), "absent\n");
}

#[test]
fn a_rule_of_the_app_is_not_a_damage() {
    let Some(phone) = Phone::new() else { return };
    phone.sql(
        TILES,
        "c.execute('create table t(a integer check(a > 0), b)')\n\
         c.execute('pragma ignore_check_constraints=on')\n\
         c.execute('insert into t values(-1, 2)')\n\
         c.execute('create table u(a text collate nocase)')\n\
         c.close()",
    );
    assert_eq!(phone.heal("tiles"), "ok");
}

#[test]
fn only_known_files_are_named() {
    assert!(files_of("com.google.android.apps.maps").is_empty());
    for file in files_of(APP) {
        let cache = file.kind == Kind::Cache;
        assert_eq!(cache, file.file == "tiles_nt.db", "{}", file.name);
    }
}

/// The power goes before each single change on the card, one after the other.
#[test]
fn a_cut_at_any_step_of_the_mending_leaves_nothing_worse() {
    let Some(phone) = Phone::new() else { return };
    let good = phone.make(USER);
    assert_eq!(phone.heal("user"), "saved");
    let copy = std::fs::read(phone.kept("user.db")).unwrap();
    let bad = [&good[..8192], &[0; 8192], &good[16384..]].concat();
    let mut steps = 0;
    loop {
        std::fs::write(phone.at(USER), &bad).unwrap();
        std::fs::write(phone.at("user.db-wal"), b"old").unwrap();
        let cut = cut_after(steps, || {
            phone.heal("user");
        });
        spoil(phone.dir.path());
        let live = std::fs::read(phone.at(USER)).unwrap();
        assert!(live == bad || live == copy, "step {steps}");
        // The good file never meets what belongs to the damaged one.
        assert!(live == bad || !phone.at("user.db-wal").exists());
        assert_eq!(std::fs::read(phone.kept("user.db")).unwrap(), copy);
        let word = phone.heal("user");
        assert!(["ok", "restored"].contains(&word.as_str()), "{word}");
        assert_eq!(std::fs::read(phone.at(USER)).unwrap(), copy);
        if !cut {
            break;
        }
        steps += 1;
    }
    assert!(steps >= 8, "{steps}");
    // The same with a cache: it is there with its damage, or gone with all that is its own.
    let good = phone.make(TILES);
    for steps in 0..20 {
        std::fs::write(phone.at(TILES), &good[..9000]).unwrap();
        std::fs::write(phone.at(&format!("{TILES}-wal")), b"old").unwrap();
        let cut = cut_after(steps, || {
            phone.heal("tiles");
        });
        let left = std::fs::read_dir(phone.at("waze/maps")).unwrap().count();
        assert!(left == 0 || phone.at(TILES).exists());
        assert_ne!(phone.heal("tiles"), "damaged");
        assert!(!phone.at(TILES).exists());
        assert!(cut || steps > 3);
    }
}

#[test]
fn a_cut_at_any_step_of_a_copy_leaves_a_whole_one() {
    let Some(phone) = Phone::new() else { return };
    for parked in [true, false] {
        let mut steps = 0;
        loop {
            let _ = std::fs::remove_dir_all(phone.dir.path().join("kept"));
            let _ = std::fs::remove_dir_all(phone.dir.path().join("work"));
            phone.make(USER);
            assert_eq!(phone.heal("user"), "saved");
            phone.sql(USER, "c.execute('delete from t where id = 1')\nc.close()");
            let live = std::fs::read(phone.at(USER)).unwrap();
            let cut = cut_after(steps, || {
                if parked {
                    phone.keep();
                } else {
                    phone.heal("user");
                }
            });
            spoil(phone.dir.path());
            assert_eq!(std::fs::read(phone.at(USER)).unwrap(), live);
            // And this very cut has ruined the file of the app.
            std::fs::write(phone.at(USER), &live[..9000]).unwrap();
            assert_eq!(phone.heal("user"), "restored", "step {steps}");
            if !cut {
                break;
            }
            steps += 1;
        }
        assert!(steps >= 6, "{steps}");
    }
}

#[test]
fn a_file_that_is_still_the_copied_one_needs_no_sqlite() {
    let Some(phone) = Phone::new() else { return };
    phone.make(USER);
    assert_eq!(phone.heal("user"), "saved");
    let blind = || {
        let answer = phone.with(|p| {
            let places = Places {
                python: "no-such-python",
                users: p.users.clone(),
                ..*p
            };
            places.heal(APP)
        });
        word(&answer.unwrap(), "user")
    };
    assert_eq!(blind(), "ok");
    // One bit in the file, or in the copy, and it is checked in full.
    for path in [phone.at(USER), phone.kept("user.db")] {
        let before = std::fs::read(&path).unwrap();
        let mut bytes = before.clone();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(blind(), "unknown");
        std::fs::write(&path, &before).unwrap();
        assert_eq!(blind(), "ok");
    }
    std::fs::write(phone.at("user.db-wal"), b"more").unwrap();
    assert_eq!(blind(), "unknown");
}
