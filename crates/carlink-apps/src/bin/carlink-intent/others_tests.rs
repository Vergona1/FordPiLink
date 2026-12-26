//! A small Pi in a folder: our own files, Bluetooth, Wi-Fi, Chromium and Android.

use super::super::tests::{cut_after, python, spoil};
use super::*;
use std::cell::RefCell;

const LINK: &str = "[LinkKey]\nKey=00\n";
const HOME: &str = "var/lib/carlink";
const DATA: &str = "var/lib/carlink/data";

struct Pi {
    dir: tempfile::TempDir,
    python: &'static str,
    /// What runs.
    running: RefCell<Vec<Run>>,
}

impl Pi {
    fn new(python: &'static str) -> Self {
        let pi = Self {
            dir: tempfile::tempdir().unwrap(),
            python,
            running: RefCell::default(),
        };
        pi.write(&format!("{HOME}/settings.json"), b"{\"a\": 1}");
        pi.write(&format!("{HOME}/last_drive.json"), b"{}");
        pi.write(&format!("{HOME}/spotify/credentials.json"), b"{\"b\": 2}");
        pi.write("etc/carlink/secrets/some_key", b"abc");
        pi.write("etc/carlink/carlink.toml", b"[shell]\nspawn = false\n");
        let network = "etc/NetworkManager/system-connections/Home.nmconnection";
        pi.write(network, b"[connection]\nid=Home\n");
        pi
    }

    fn at(&self, file: &str) -> PathBuf {
        self.dir.path().join(file)
    }

    fn write(&self, file: &str, bytes: &[u8]) {
        std::fs::create_dir_all(self.at(file).parent().unwrap()).unwrap();
        std::fs::write(self.at(file), bytes).unwrap();
    }

    fn read(&self, file: &str) -> Vec<u8> {
        std::fs::read(self.at(file)).unwrap()
    }

    /// A database with 50 rows, or `rows`.
    fn database(&self, file: &str, rows: u32) -> Vec<u8> {
        std::fs::create_dir_all(self.at(file).parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(self.at(file));
        let code = "import sqlite3, sys\n\
                    c = sqlite3.connect(sys.argv[1])\n\
                    c.execute('create table t(a, b)')\n\
                    c.executemany('insert into t values(?, ?)', [(n, 'x' * 100) for n in range(int(sys.argv[2]))])\n\
                    c.commit()\n\
                    c.close()";
        let mut run = Command::new(self.python);
        run.args(["-c", code])
            .arg(self.at(file))
            .arg(rows.to_string());
        assert!(run.status().unwrap().success());
        self.read(file)
    }

    fn with<T>(&self, work: impl FnOnce(&Places<'_>) -> T) -> T {
        let runs = |run: &Run| self.running.borrow().contains(run);
        let own = Owner::of(&std::fs::metadata(self.dir.path()).unwrap()).uid;
        work(&Places {
            apps: (&self.at(HOME), &["data", "data"]),
            kept: &self.at("kept"),
            work: &self.at("work"),
            python: self.python,
            users: own..=own,
            runs: &runs,
            nobody: None,
            until: Instant::now() + Duration::from_secs(60),
        })
    }

    fn heal(&self, part: Part) -> String {
        self.with(|p| p.heal_others(self.dir.path(), part)).unwrap()
    }

    fn keep(&self) -> String {
        let portion = Instant::now() + Duration::from_secs(60);
        self.with(|p| p.keep_others(self.dir.path(), portion))
            .unwrap()
    }

    /// The Pi starts anew.
    fn start(&self) {
        let _ = std::fs::remove_dir_all(self.at("work"));
    }
}

fn said(answer: &str, line: &str) -> bool {
    answer.lines().any(|l| l == line)
}

#[test]
fn what_a_cut_has_ruined_comes_back_before_the_programs_start() {
    let pi = Pi::new("no-such-python");
    let phone = "var/lib/bluetooth/00:11:22:33:44:55/AA:BB:CC:DD:EE:FF/info";
    let phone: &str = &phone.replace(':', &BETWEEN.to_string());
    pi.write(phone, LINK.as_bytes());
    let answer = pi.keep();
    assert!(said(&answer, "own.saved=2"), "{answer}");
    assert!(said(&answer, "bluetooth.saved=1"), "{answer}");
    assert!(said(&answer, "wifi.saved=1"), "{answer}");
    assert!(said(&answer, "rest=15"), "{answer}");
    let again = pi.keep();
    assert!(!again.contains("saved") && said(&again, "own.same=2"));
    let network = "etc/NetworkManager/system-connections/Home.nmconnection";
    let all = [
        (phone, "bluetooth"),
        (network, "wifi"),
        ("etc/carlink/secrets/some_key", "key"),
        ("etc/carlink/carlink.toml", "config"),
        ("var/lib/carlink/settings.json", "own"),
        ("var/lib/carlink/spotify/credentials.json", "own"),
    ];
    pi.start();
    for (file, label) in all {
        let good = pi.read(file);
        for bad in [vec![0; good.len()], b"\0".to_vec()] {
            pi.write(file, &bad);
            let answer = pi.heal(Part::Start);
            assert!(said(&answer, &format!("{label}.restored=1")), "{answer}");
            assert_eq!(pi.read(file), good, "{file}");
        }
    }
    // Two of these programs can leave an empty file.
    for (file, label) in &all[..2] {
        let good = pi.read(file);
        pi.write(file, b"");
        assert!(said(&pi.heal(Part::Start), &format!("{label}.restored=1")));
        assert_eq!(pi.read(file), good);
    }
    // The answer names nothing of the owner.
    for name in ["Home", "AA:BB", "some_key"] {
        assert!(!pi.heal(Part::Start).contains(name));
    }
}

#[test]
fn what_the_owner_removes_stays_away_with_its_copies() {
    let pi = Pi::new("no-such-python");
    let credentials = "var/lib/carlink/spotify/credentials.json";
    let network = "etc/NetworkManager/system-connections/Home.nmconnection";
    let copies = |of: &str| {
        let all = std::fs::read_dir(pi.at("kept").join(of)).unwrap();
        let names = all.map(|e| e.unwrap().file_name().into_string().unwrap());
        names.collect::<Vec<_>>()
    };
    pi.keep();
    // Removed while the Pi runs.
    std::fs::remove_file(pi.at(credentials)).unwrap();
    std::fs::remove_file(pi.at(network)).unwrap();
    pi.keep();
    assert!(!copies("own").iter().any(|n| n.contains("credentials")));
    let networks = "etc.NetworkManager.system-connections";
    assert!(copies(networks).is_empty());
    // Emptied right before a cut, so that no copy could follow: it does not come back.
    pi.write(credentials, b"{}");
    pi.keep();
    pi.write(credentials, b"");
    pi.start();
    pi.heal(Part::Start);
    assert_eq!(pi.read(credentials), b"");
    // Gone at a start: nobody knows why, so the copy waits.
    pi.keep();
    let settings = "var/lib/carlink/settings.json";
    std::fs::remove_file(pi.at(settings)).unwrap();
    pi.start();
    pi.heal(Part::Start);
    pi.keep();
    assert!(!pi.at(settings).exists());
    assert!(copies("own").iter().any(|n| n == "settings.json.db"));
}

#[test]
fn what_is_removed_before_the_first_copies_of_a_drive_goes_with_its_copies() {
    let pi = Pi::new("no-such-python");
    let phone = "var/lib/bluetooth/00:11:22:33:44:55/AA:BB:CC:DD:EE:FF/info";
    let phone: &str = &phone.replace(':', &BETWEEN.to_string());
    pi.write(phone, LINK.as_bytes());
    pi.keep();
    let removed = [
        format!("{HOME}/spotify/credentials.json"),
        "etc/NetworkManager/system-connections/Home.nmconnection".to_owned(),
    ];
    let copies = || {
        let groups = std::fs::read_dir(pi.at("kept")).unwrap().flatten();
        let groups = groups.filter(|group| group.path().is_dir());
        let files = groups.flat_map(|group| std::fs::read_dir(group.path()).unwrap());
        let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
        let of = |name: &String| ["credentials", "Home", "info"].map(|n| name.contains(n));
        let left = names.filter(|name| of(name).contains(&true));
        left.collect::<Vec<_>>()
    };
    assert!(copies().len() >= 3);
    pi.start();
    pi.heal(Part::Start);
    for file in removed {
        std::fs::remove_file(pi.at(&file)).unwrap();
    }
    // Bluetooth removes the folder of the phone.
    std::fs::remove_dir_all(pi.at(phone).parent().unwrap()).unwrap();
    pi.keep();
    assert_eq!(copies(), Vec::<String>::new());
}

#[test]
fn short_drives_come_to_the_last_app_as_well() {
    let pi = Pi::new("no-such-python");
    let app = |n: u32| format!("org.example.app{n:02}");
    let write = |drive: u8| {
        for n in 0..30 {
            pi.write(&format!("{DATA}/app/{}-1/base.apk", app(n)), b"");
            let filler = vec![b'a' + drive; 250 << 10];
            let text = format!("<map>{}</map>", String::from_utf8_lossy(&filler));
            let file = format!("{DATA}/data/{}/shared_prefs/login.xml", app(n));
            pi.write(&file, text.as_bytes());
        }
    };
    let copy = |n: u32| {
        let folder = key_of(&app(n));
        pi.at(&format!("kept/{folder}/shared_prefs!login.xml.db"))
    };
    write(0);
    // One call writes so much at most, and there is one in each drive.
    assert!(pi.keep().contains("app.waits="));
    assert!(copy(0).exists() && !copy(29).exists());
    write(1);
    pi.start();
    pi.keep();
    assert!(copy(29).exists());
    // What has not changed is not checked again after a start.
    for _ in 0..3 {
        pi.keep();
    }
    assert!(!pi.at("kept/next").exists());
    pi.start();
    let answer = pi.keep();
    assert!(said(&answer, "app.same=30"), "{answer}");
    assert!(!answer.contains(".ok=") && !answer.contains(".saved="));
}

#[test]
fn a_place_that_the_owner_deletes_stays_in_no_copy() {
    let pi = Pi::new("no-such-python");
    let file = format!("{HOME}/usual_places.json");
    let anywhere = |word: &str| {
        let all = std::fs::read_dir(pi.at("kept/own")).unwrap();
        let mut all = all.map(|e| std::fs::read(e.unwrap().path()).unwrap());
        all.any(|copy| String::from_utf8_lossy(&copy).contains(word))
    };
    let known = format!("{{\"places\": [\"Climbing\", \"Bakery\", \"{:900}\"]}}", "");
    pi.write(&file, known.as_bytes());
    pi.keep();
    // It is mended like all others, and what was damaged stays nowhere.
    pi.start();
    pi.write(&file, &known.as_bytes()[..200]);
    assert!(said(&pi.heal(Part::Start), "own.restored=1"));
    assert_eq!(pi.read(&file), known.as_bytes());
    assert!(!pi.at("kept/own/usual_places.json.broken").exists());
    // One place goes, and the file is much smaller.
    pi.write(&file, b"{\"places\": [\"Bakery\"]}");
    pi.start();
    pi.keep();
    assert!(anywhere("Bakery") && !anywhere("Climbing"));
    // All of them, before anything was copied since this start.
    pi.start();
    std::fs::remove_file(pi.at(&file)).unwrap();
    pi.keep();
    assert!(!anywhere("Bakery"));
}

#[test]
fn every_app_that_the_owner_installs_and_every_browser_is_looked_after() {
    let Some(python) = python() else { return };
    let pi = Pi::new(python);
    let app = |file: &str| format!("{DATA}/data/org.example.later/{file}");
    let signed_in = app("databases/account.db");
    let prefs = app("shared_prefs/login.xml");
    let accounts = format!("{DATA}/system_ce/0/accounts_ce.db");
    let cookies = format!("{HOME}/chromium-starlink/Default/Cookies");
    pi.write(
        &format!("{DATA}/app/~~r-_x==/org.example.later-Ab-1==/base.apk"),
        b"",
    );
    let files = [&signed_in, &accounts, &cookies];
    let good = files.map(|file| pi.database(file, 50));
    pi.write(&prefs, b"<?xml version='1.0'?><map/>\n");
    // Not of the owner's choice, and not worth it.
    pi.database(
        &format!("{DATA}/data/com.android.calendar/databases/c.db"),
        5,
    );
    pi.database(&app("databases/picture_cache.db"), 5);
    pi.write(&app("databases/account.db-journal"), b"");
    pi.write(&app("files/map.bin"), &[1; 9000]);
    // Everything runs, and nothing of it is touched.
    let browser = Run::Browser(pi.at(HOME).join("chromium-starlink"));
    *pi.running.borrow_mut() = vec![Run::Android, browser.clone()];
    let answer = pi.keep();
    for line in ["app.saved=2", "android.saved=1", "web.saved=1"] {
        assert!(said(&answer, line), "{line}: {answer}");
    }
    assert!(!pi.at("kept/app.com.android.calendar").exists());
    for (file, good) in files.iter().zip(&good) {
        assert_eq!(&pi.read(file), good);
    }
    // While it runs nothing is mended.
    pi.write(&cookies, b"damaged");
    pi.write(&accounts, b"damaged");
    let answer = pi.heal(Part::Later);
    assert!(said(&answer, "web.busy=1") && said(&answer, "android.busy=1"));
    pi.running.borrow_mut().clear();
    pi.start();
    pi.write(&signed_in, &good[0][..5000]);
    pi.write(&prefs, b"<?xml version='1.0'?><ma");
    let answer = pi.heal(Part::Later);
    for line in ["app.restored=2", "android.restored=1", "web.restored=1"] {
        assert!(said(&answer, line), "{line}: {answer}");
    }
    for file in files {
        let mut ask = Command::new(python);
        let code = "import sqlite3, sys\n\
                    c = sqlite3.connect(sys.argv[1])\n\
                    assert c.execute('select count(*) from t').fetchone()[0] == 50";
        ask.args(["-c", code]).arg(pi.at(file));
        assert!(ask.status().unwrap().success());
    }
    // Android takes an open change of its settings back by itself.
    pi.write(&prefs, b"half");
    pi.write(&format!("{prefs}.bak"), b"<map/>");
    pi.heal(Part::Later);
    assert_eq!(pi.read(&prefs), b"half");
    // He removes the app: nothing of it stays with us.
    pi.write(&format!("{DATA}/app/org.other-1/base.apk"), b"");
    std::fs::remove_dir_all(pi.at(&format!("{DATA}/app/~~r-_x=="))).unwrap();
    std::fs::remove_dir_all(pi.at(&app(""))).unwrap();
    assert!(pi.at("kept/app.org.example.later").exists());
    pi.keep();
    assert!(!pi.at("kept/app.org.example.later").exists());
}

#[test]
fn one_ruined_thing_keeps_nothing_else_from_its_check() {
    let pi = Pi::new("no-such-python");
    pi.keep();
    // A folder where a file was, and the copies of one group gone bad.
    std::fs::remove_file(pi.at("etc/carlink/carlink.toml")).unwrap();
    std::fs::create_dir(pi.at("etc/carlink/carlink.toml")).unwrap();
    let copy = "kept/etc.carlink.secrets/some_key.db";
    pi.write(copy, b"\0");
    pi.write("etc/carlink/secrets/some_key", b"\0\0\0");
    pi.write(&format!("{HOME}/settings.json"), b"{\"a\"");
    let answer = pi.heal(Part::Start);
    assert!(said(&answer, "key.damaged=1"), "{answer}");
    assert!(said(&answer, "own.restored=1"), "{answer}");
    // Without time nothing is changed, and it ends.
    pi.write(&format!("{HOME}/settings.json"), b"{\"a\"");
    let answer = pi.with(|p| {
        let places = Places {
            until: Instant::now(),
            users: p.users.clone(),
            ..*p
        };
        places.heal_others(pi.dir.path(), Part::Start).unwrap()
    });
    assert!(said(&answer, "own.late=13"), "{answer}");
    assert_eq!(pi.read(&format!("{HOME}/settings.json")), b"{\"a\"");
}

#[test]
fn a_file_that_changes_all_the_time_is_copied_once_in_a_minute() {
    let pi = Pi::new("no-such-python");
    let settings = format!("{HOME}/settings.json");
    pi.keep();
    let copy = pi.read("kept/own/settings.json.db");
    for n in 0..5 {
        pi.write(&settings, format!("{{\"a\": {n}00}}").as_bytes());
        let answer = pi.keep();
        assert!(said(&answer, "own.later=1"), "{answer}");
    }
    assert_eq!(pi.read("kept/own/settings.json.db"), copy);
    // With no time left for more the next call comes sooner and goes on.
    let answer = pi.with(|p| p.keep_others(pi.dir.path(), Instant::now()));
    let answer = answer.unwrap();
    assert!(said(&answer, "own.waits=13") && said(&answer, "rest=5"));
}

#[test]
fn files_without_an_answer_and_strange_folders_take_nothing_from_the_others() {
    // Without Python no database gets an answer.
    let pi = Pi::new("no-such-python");
    pi.write(&format!("{HOME}/chromium/Default/Cookies"), b"some bytes");
    // Files where folders are expected.
    pi.write(&format!("{HOME}/chromium-old"), b"");
    pi.write("kept/web.chromium-old", b"");
    pi.write("kept/bluetooth", b"");
    pi.write("var/lib/bluetooth/note", b"");
    for _ in 0..2 {
        let answer = pi.keep();
        assert!(said(&answer, "web.unknown=1"), "{answer}");
        assert!(answer.contains("wifi.") && answer.contains("rest="));
    }
    // It is not asked at each call. After a start of the Pi it is.
    let note = pi.at("work/web.chromium.Default!Cookies.asked");
    assert!(is_young(&note));
    let long_ago = std::time::SystemTime::now() - ASK_AGAIN;
    let file = File::options().write(true).open(&note).unwrap();
    file.set_modified(long_ago).unwrap();
    drop(file);
    assert!(!is_young(&note));
    // Who opens Waze does not wait for these copies.
    pi.with(|p| {
        let others = p.turn(LOCK, Instant::now());
        assert!(others.is_some() && p.turn(LOCK, Instant::now()).is_none());
        assert!(p.turn("lock", Instant::now()).is_some());
    });
}

#[test]
fn one_call_does_not_write_more_than_the_pause_after_it_allows() {
    let pi = Pi::new("no-such-python");
    let large = vec![b'x'; 3 << 20];
    for n in 0..5 {
        pi.write(&format!("etc/carlink/secrets/large_{n}"), &large);
    }
    let answer = pi.keep();
    assert!(answer.contains(".waits="), "{answer}");
    let rest = answer.lines().find_map(|l| l.strip_prefix("rest="));
    let rest: u64 = rest.unwrap().parse().unwrap();
    assert!((160..=300).contains(&rest), "{rest}");
    let written = rest * PACE;
    assert!(written < MAX_CALL + (4 << 20), "{written}");
}

#[test]
fn a_cut_at_any_step_of_the_copies_and_the_mending_loses_nothing() {
    let mut steps = 0;
    loop {
        let pi = Pi::new("no-such-python");
        let settings = format!("{HOME}/settings.json");
        pi.keep();
        pi.start();
        // The cut comes while a new copy is made ...
        pi.write(&settings, b"{\"a\": 2}");
        let first = cut_after(steps, || {
            pi.heal(Part::Start);
        });
        spoil(pi.dir.path());
        // ... has ruined the file, and comes again while it is mended.
        pi.write(&settings, b"");
        pi.write(&settings, &[0; 8]);
        let second = cut_after(steps, || {
            pi.heal(Part::Start);
        });
        spoil(pi.dir.path());
        pi.heal(Part::Start);
        let now = pi.read(&settings);
        let whole = [&b"{\"a\": 1}"[..], b"{\"a\": 2}"];
        assert!(whole.contains(&now.as_slice()), "step {steps}");
        if !first && !second {
            break;
        }
        steps += 1;
    }
    assert!(steps >= 8, "{steps}");
}

#[test]
fn names_come_back_from_their_copies_and_nothing_else_does() {
    let folder = ["app_webview".to_owned(), "Default".to_owned()];
    let name = name_of(&folder, "Cookies").unwrap();
    let known = from_name(&name).unwrap();
    assert_eq!(
        (known.folder.as_slice(), &*known.file),
        (&folder[..], "Cookies")
    );
    for bad in ["a!b", "x.old", "a\nb"] {
        assert_eq!(name_of(&folder, bad), None);
    }
    for bad in ["", "..!x.db", "databases!..!x.db", "databases!", "x.db"] {
        assert!(from_name(bad).is_none(), "{bad}");
    }
    assert_eq!(package_in("com.waze-Ab-C=="), Some("com.waze"));
    assert_eq!(package_in("~~Ab-C=="), None);
}

#[test]
fn the_browser_profiles_of_the_settings_are_among_those_with_copies() {
    let apps = carlink_core::Config::default().apps;
    let youtube = apps.youtube.profile_dir;
    let sign_in = PathBuf::from(format!("{}-signin", youtube.display()));
    let pi = Pi::new("no-such-python");
    for profile in [youtube, sign_in, apps.starlink.profile_dir] {
        let profile = profile.to_str().unwrap().trim_start_matches('/').to_owned();
        std::fs::create_dir_all(pi.at(&profile)).unwrap();
        let groups = browsers(pi.dir.path()).unwrap();
        let run = Run::Browser(pi.dir.path().join(&profile));
        assert!(groups.iter().any(|g| g.run == run), "{profile}");
    }
}

#[test]
fn no_file_of_waze_is_copied_or_checked_twice() {
    for (name, folder, file, _) in WAZE {
        let folder: Vec<String> = folder.iter().map(|f| (*f).to_owned()).collect();
        assert_eq!(form_in(&folder, file), None, "{name}");
    }
    assert_ne!(key_of(WAZE_PACKAGE), WAZE_PACKAGE);
}

#[test]
fn half_of_a_new_network_gets_no_copy() {
    let pi = Pi::new("no-such-python");
    pi.write(
        "etc/NetworkManager/system-connections/0a1b.new",
        b"[connection]\nid=Half\n",
    );
    let answer = pi.keep();
    assert!(said(&answer, "wifi.saved=1"), "{answer}");
}
