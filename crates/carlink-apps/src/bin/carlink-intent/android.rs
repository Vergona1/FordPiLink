//! The state of Android as a whole: the size of its picture, what the status bar
//! shows, whether Android works, and ending one that does not.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use carlink_apps::android_size::{Drawing, SCALES, ZOOMS};

use super::{
    GMAPS_PACKAGE, WAYDROID_ENV, WAZE_PACKAGE, end, one_call, reply_detail, run_script, shell,
};

/// Apps made for an upright phone stay inside the picture instead of turning
/// it, and apps that refuse another size get it all the same.
const ANY_SHAPE: &str = "wm set-ignore-orientation-request true\n\
                         settings put global force_resizable_activities 1\n";

/// Sets what Android draws on: width, height, zoom and scale as in [`Drawing::of`].
pub fn area(args: [&str; 4]) -> Result<String> {
    let drawing = drawing(args)?;
    let out = shell(&area_script(drawing), one_call())?;
    area_answer(&out.stdout, drawing).with_context(|| {
        format!(
            "Android did not take the size: {}",
            reply_detail(&out.stdout, &out.stderr)
        )
    })
}

fn drawing(args: [&str; 4]) -> Result<Drawing> {
    let edge = |text: &str| -> Result<u32> {
        let size = text.parse().context("not a size")?;
        if !(200..=4096).contains(&size) {
            bail!("not the size of a screen");
        }
        Ok(size)
    };
    let area = (edge(args[0])?, edge(args[1])?);
    let zoom: u16 = args[2].parse().context("not a number")?;
    if !ZOOMS.contains(&zoom) {
        bail!("not a useful zoom");
    }
    let scale: u16 = args[3].parse().context("not a number")?;
    if !SCALES.contains(&scale) {
        bail!("not a useful scale");
    }
    Ok(Drawing::of(area, zoom, scale))
}

/// What Android has already is not set again: each change makes the apps build their
/// screen anew. The last line of `wm size` is "Override size: 948x706" or "Physical
/// size: 1920x882", that of `wm density` "Override density: 216"; the first line of
/// `wm size` is always the physical one.
fn area_script(d: Drawing) -> String {
    let (size, density) = (format!("{}x{}", d.width, d.height), d.density);
    format!(
        "{ANY_SHAPE}\
         size() {{ wm size | tail -n 1 | tr -dc '0-9x'; }}\n\
         density() {{ wm density | tail -n 1 | tr -dc '0-9'; }}\n\
         [ \"$(size)\" = {size} ] || wm size {size}\n\
         [ \"$(density)\" = {density} ] || wm density {density}\n\
         echo \"session=$(wm size | head -n 1 | tr -dc '0-9x')\"\n\
         echo \"area=$(size)\"\n\
         echo \"density=$(density)\"\nexit\n"
    )
}

/// `None` when Android has something else than it was told: while it starts it takes
/// nothing, and the script ends well all the same.
fn area_answer(stdout: &str, d: Drawing) -> Option<String> {
    let has = |line: &str| stdout.lines().any(|l| l.trim() == line);
    let mut lines = stdout.lines().map(str::trim);
    let session = lines.find(|l| l.starts_with("session="))?;
    let taken = has(&format!("area={}x{}", d.width, d.height));
    (taken && has(&format!("density={}", d.density))).then(|| format!("{session}\n"))
}

const DENSITY: &str = "echo \"density=$(wm density | tail -n 1 | tr -dc '0-9')\"\nexit\n";

/// The density that Android has now, which tells the scale it draws with.
pub fn density_now() -> Result<String> {
    let out = shell(DENSITY, one_call())?;
    density_line(&out.stdout).with_context(|| {
        format!(
            "Android did not tell its density: {}",
            reply_detail(&out.stdout, &out.stderr)
        )
    })
}

fn density_line(stdout: &str) -> Option<String> {
    let mut lines = stdout.lines().map(str::trim);
    let number = lines.find_map(|l| l.strip_prefix("density="))?;
    let number: u32 = number.parse().ok()?;
    Some(format!("density={number}\n"))
}

/// The clock, the battery and the other small pictures at the top go. The bar
/// itself stays, so that apps which hide it and dialogs work as before. Android
/// forgets this with each start.
const QUIET_BAR: &str =
    "cmd statusbar send-disable-flag clock system-icons notification-icons && echo quiet\nexit\n";

pub fn quiet_bar() -> Result<String> {
    let out = shell(QUIET_BAR, one_call())?;
    if is_quiet(&out.stdout, &out.stderr) {
        return Ok("quiet\n".to_owned());
    }
    bail!(
        "Android kept its status bar: {}",
        reply_detail(&out.stdout, &out.stderr)
    )
}

fn is_quiet(stdout: &str, stderr: &str) -> bool {
    stdout.lines().any(|l| l.trim() == "quiet") && !super::location_refused(stdout, stderr)
}

/// Our own note in Android's settings: we have made the apps quiet, so we may undo it.
/// It keeps what was there before, `1:<banners>:<Google Maps>:<Waze>`: 0 or 1, and
/// `ignore`, `deny` or `default`. A plain `1` is an older one, without that.
const QUIET_MARK: &str = "fordpilink_quiet_apps";

/// `mode` tells what a map app may do with picture in picture, and nothing when Android
/// does not say it. Allowed is Android's default. `let_be` changes it, and clears `ok`
/// when Android did not take it.
const QUIET_PARTS: &str = "mode() {\n\
    case \"$(cmd appops get $1 PICTURE_IN_PICTURE | grep -v '^Uid mode')\" in\n\
    '') ;;\n\
    *'PICTURE_IN_PICTURE: ignore'*) echo ignore;;\n\
    *'PICTURE_IN_PICTURE: deny'*) echo deny;;\n\
    *) echo default;;\n\
    esac\n\
    }\n\
    let_be() {\n\
    pm path $1 >/dev/null || return 0\n\
    cmd appops set $1 PICTURE_IN_PICTURE $2\n\
    [ \"$(mode $1)\" = $2 ] || ok=\n\
    }\n";

/// No banner of any app comes over another one, and the map apps leave no small map
/// of theirs over other apps. The notifications themselves still arrive. Android
/// keeps both settings over its starts. Fixed: a caller must not be able to change
/// the rights of other apps.
fn quiet_apps_script(on: bool) -> String {
    const BANNERS: &str = "heads_up_notifications_enabled";
    let start = format!(
        "pm path android >/dev/null || exit 0\n\
         {QUIET_PARTS}ok=1\n\
         note=$(settings get global {QUIET_MARK})\n"
    );
    let set = format!(
        "settings put global {BANNERS} $banners\n\
         [ \"$(settings get global {BANNERS})\" = $banners ] || ok=\n\
         let_be {GMAPS_PACKAGE} $gmaps\n\
         let_be {WAZE_PACKAGE} $waze\n\
         [ -n \"$ok\" ] || exit 0\n"
    );
    if on {
        // What was there is written down first, and only once: later it is our own.
        return format!(
            "{start}case \"$note\" in\n\
             1|1:*) ;;\n\
             null)\n\
             old=$(settings get global {BANNERS})\n\
             case \"$old\" in '') exit 0;; 0) ;; *) old=1;; esac\n\
             note=1:$old\n\
             for p in {GMAPS_PACKAGE} {WAZE_PACKAGE}; do\n\
             old=default\n\
             if pm path $p >/dev/null; then old=$(mode $p); fi\n\
             [ -n \"$old\" ] || exit 0\n\
             note=$note:$old\n\
             done\n\
             settings put global {QUIET_MARK} $note\n\
             [ \"$(settings get global {QUIET_MARK})\" = $note ] || exit 0;;\n\
             *) exit 0;;\n\
             esac\n\
             banners=0 gmaps=ignore waze=ignore\n\
             {set}echo quiet=on\nexit\n"
        );
    }
    // Only known words are taken from the note; else it is Android's default.
    format!(
        "{start}case \"$note\" in\n\
         1|1:*) ;;\n\
         null) echo quiet=own; exit 0;;\n\
         *) exit 0;;\n\
         esac\n\
         banners=1 gmaps=default waze=default\n\
         case \"$note\" in 1:0:*) banners=0;; esac\n\
         case \"$note\" in 1:?:ignore:*) gmaps=ignore;; 1:?:deny:*) gmaps=deny;; esac\n\
         case \"$note\" in 1:?:*:ignore) waze=ignore;; 1:?:*:deny) waze=deny;; esac\n\
         {set}settings delete global {QUIET_MARK} >/dev/null\n\
         echo quiet=off\nexit\n"
    )
}

pub fn quiet_apps(on: bool) -> Result<String> {
    let out = shell(&quiet_apps_script(on), one_call())?;
    let answer = quiet_apps_answer(&out.stdout, on);
    answer.map(str::to_owned).with_context(|| {
        format!(
            "Android kept its banners or floating maps: {}",
            reply_detail(&out.stdout, &out.stderr)
        )
    })
}

fn quiet_apps_answer(stdout: &str, on: bool) -> Option<&'static str> {
    let known: &[&str] = if on {
        &["quiet=on\n"]
    } else {
        &["quiet=off\n", "quiet=own\n"]
    };
    let said = |word: &str| stdout.lines().any(|l| l.trim() == word.trim_end());
    known.iter().copied().find(|word| said(word))
}

/// Until the user of Android is unlocked, most apps cannot be found. That is up to
/// some tenths of a second after `sys.boot_completed`. Only the known words count: an
/// Android that says something else is not waited for.
const LOCKED: &str = "locked() {\n\
    case \"$(cmd activity get-started-user-state 0 2>/dev/null)\" in\n\
    BOOTING*|RUNNING_LOCKED*|RUNNING_UNLOCKING*) return 0;;\n\
    esac\n\
    return 1\n\
    }\n";

/// Waits up to about 4 s for the end of Android's start. The looks are made inside
/// Android: each start of `waydroid shell` costs the Pi much more.
const WAIT_BOOTED: &str = "n=0\n\
    while [ $n -lt 20 ]; do\n\
    [ \"$(getprop sys.boot_completed)\" = 1 ] && ! locked && break\n\
    sleep 0.2\n\
    n=$((n + 1))\n\
    done\n";

/// What the daemon decides from: only states of Android's own parts.
const STATE: &str = "boot=$(getprop sys.boot_completed)\n\
    echo \"boot=$boot\"\n\
    [ \"$boot\" = 1 ] && locked && echo user=locked\n\
    case \"$(getprop service.bootanim.exit):$(getprop init.svc.bootanim)\" in\n\
    1:*|*:stopped) echo picture=over;;\n\
    esac\n\
    echo \"composer=$(getprop init.svc.vendor.hwcomposer-2-1)\"\n\
    echo \"flinger=$(getprop init.svc.surfaceflinger)\"\n\
    echo \"starts=$(getprop sys.system_server.start_count)\"\n\
    for s in window activity; do\n\
    case \"$(service check $s)\" in\n\
    *': found'*) echo $s=found;;\n\
    *) echo $s=missing;;\n\
    esac\n\
    done\nexit\n";

/// Whether the container runs, and what Android in it says about itself. A
/// container that sleeps is not asked: it would not answer. With `wait` the answer
/// comes when Android has started, or after some seconds.
pub fn state(wait: bool) -> Result<String> {
    // Without a word about the container the daemon takes Android as it is: a tool
    // that is missing here must not end an Android that works.
    let Ok(container) = container_state() else {
        return Ok(String::new());
    };
    let mut answer = format!("container={container}\n");
    if container == "RUNNING" {
        // Without an answer of Android the daemon gets the first line alone.
        if let Ok(out) = shell(&state_script(wait), one_call()) {
            answer.push_str(&plain_lines(&out.stdout));
        }
    }
    Ok(answer)
}

fn state_script(wait: bool) -> String {
    let wait = if wait { WAIT_BOOTED } else { "" };
    format!("{LOCKED}{wait}{STATE}")
}

fn plain_lines(stdout: &str) -> String {
    let plain = |l: &&str| {
        let ok = |c: char| c.is_ascii_alphanumeric() || "=_-".contains(c);
        l.len() < 60 && l.contains('=') && l.chars().all(ok)
    };
    let lines = stdout.lines().map(str::trim).filter(plain).take(20);
    lines.map(|l| format!("{l}\n")).collect()
}

/// Where Waydroid has its one container.
const CONTAINER: [&str; 4] = ["-P", "/var/lib/waydroid/lxc", "-n", "waydroid"];

fn container_state() -> Result<String> {
    let mut command = Command::new("/usr/bin/lxc-info");
    command.args(CONTAINER).arg("-sH");
    command.env_clear().envs(WAYDROID_ENV);
    let out = run_script(command, "", one_call())?;
    container_word(&out.stdout).context("lxc-info did not tell the state")
}

fn container_word(stdout: &str) -> Option<String> {
    let word = stdout.trim();
    let known = [
        "STOPPED", "STARTING", "RUNNING", "STOPPING", "ABORTING", "FREEZING", "FROZEN", "THAWED",
    ];
    known.contains(&word).then(|| word.to_owned())
}

/// The control groups of the system. LXC puts its container beside the slices of
/// systemd, see `deploy/systemd/slices/weight.conf`.
const GROUPS: &str = "/sys/fs/cgroup";
const PAYLOAD: &str = "lxc.payload.waydroid";
/// The files with a share, the low one and the usual one. A kernel or a card
/// scheduler without the last two leaves them out.
const SHARES: [(&str, &str, &str); 3] = [
    ("cpu.weight", "25", "100"),
    ("io.weight", "default 25", "default 100"),
    ("io.bfq.weight", "default 25", "default 100"),
];
/// The container is there a moment after its session was started.
const PACE_WAIT: Duration = Duration::from_secs(8);

/// Sets how much Android gets when others want the processor or the card as well.
/// Alone it still gets everything. A new container starts with the usual share.
pub fn pace(word: &str) -> Result<String> {
    let (low, wait) = match word {
        "low" => (true, PACE_WAIT),
        "normal" => (false, Duration::ZERO),
        _ => bail!("low or normal"),
    };
    let until = Instant::now() + wait;
    loop {
        if set_shares(Path::new(GROUPS), low)? {
            return Ok("set\n".to_owned());
        }
        if Instant::now() >= until {
            return Ok("absent\n".to_owned());
        }
        thread::sleep(Duration::from_millis(200));
    }
}

/// Whether programs of Android run. When nobody can tell, they may.
pub fn is_there() -> bool {
    runs_in(Path::new(GROUPS))
}

fn runs_in(groups: &Path) -> bool {
    let Ok(all) = std::fs::read_dir(groups) else {
        return true;
    };
    all.flatten().any(|entry| {
        let name = entry.file_name();
        let events = || std::fs::read_to_string(entry.path().join("cgroup.events"));
        name.to_str().is_some_and(|n| n.starts_with(PAYLOAD))
            && !events().is_ok_and(|text| text.lines().any(|l| l == "populated 0"))
    })
}

/// `true` when there is a container. After one that did not end well the next one
/// has a number behind its name.
fn set_shares(groups: &Path, low: bool) -> Result<bool> {
    let mut found = false;
    for entry in std::fs::read_dir(groups).context("no control groups")? {
        let entry = entry?;
        let name = entry.file_name();
        let number = name.to_str().and_then(|n| n.strip_prefix(PAYLOAD));
        let number = number.map(|n| n.trim_start_matches('-'));
        if !number.is_some_and(|n| n.chars().all(|c| c.is_ascii_digit())) {
            continue;
        }
        for (at, (file, less, usual)) in SHARES.into_iter().enumerate() {
            let share = if low { less } else { usual };
            // Never made anew: only the kernel has these files.
            let open = std::fs::OpenOptions::new()
                .write(true)
                .open(entry.path().join(file));
            let set = open.and_then(|mut f| f.write_all(share.as_bytes()));
            found |= at == 0 && set.is_ok();
        }
    }
    Ok(found)
}

/// The daemon waits 45 s for this helper: 10 + 20 + 10 and a little.
const RESTART_LIMIT: Duration = Duration::from_secs(20);
const STOPPED_LIMIT: Duration = Duration::from_secs(10);

/// Ends an Android whose session is over and that is still there. It lost the
/// screen, and `waydroid session stop` cannot end it. Waydroid's own service still
/// believes in the old session then, so it starts anew as well.
pub fn stop() -> Result<String> {
    if container_state()? != "STOPPED" {
        let mut kill = Command::new("/usr/bin/lxc-stop");
        kill.args(CONTAINER).arg("-k");
        kill.env_clear().envs(WAYDROID_ENV);
        // What counts is the state below.
        let _ = run_script(kill, "", one_call());
        restart_service();
        let until = Instant::now() + STOPPED_LIMIT;
        while container_state()? != "STOPPED" {
            if Instant::now() >= until {
                bail!("the container does not stop");
            }
            thread::sleep(super::POLL);
        }
    }
    Ok("stopped\n".to_owned())
}

fn restart_service() {
    let mut command = Command::new("/usr/bin/systemctl");
    command.args(["restart", "waydroid-container.service"]);
    command.env_clear().envs(WAYDROID_ENV);
    command.stdin(Stdio::null()).stdout(Stdio::null());
    let Ok(mut child) = command.spawn() else {
        return;
    };
    let until = Instant::now() + RESTART_LIMIT;
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() >= until {
            // systemd goes on with it all the same.
            end(&mut child);
            return;
        }
        thread::sleep(super::POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAZE: [&str; 4] = ["1186", "882", "100", "80"];

    #[test]
    fn a_container_counts_as_running_until_its_last_program_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!runs_in(dir.path()));
        let group = dir.path().join("lxc.payload.waydroid-1");
        std::fs::create_dir(&group).unwrap();
        assert!(runs_in(dir.path()), "nobody can tell");
        for (events, runs) in [("populated 1\nfrozen 0\n", true), ("populated 0\n", false)] {
            std::fs::write(group.join("cgroup.events"), events).unwrap();
            assert_eq!(runs_in(dir.path()), runs);
        }
        assert!(runs_in(&dir.path().join("none")));
    }

    #[test]
    fn a_size_that_android_did_not_take_is_a_failure() {
        let answer = |text: &str| area_answer(text, drawing(WAZE).unwrap());
        assert_eq!(
            answer("session=1920x882\narea=948x706\ndensity=216\n").as_deref(),
            Some("session=1920x882\n")
        );
        // Android still starts, or kept what it had.
        for text in [
            "session=\narea=\ndensity=\n",
            "session=1920x882\narea=1920x882\ndensity=216\n",
            "session=1920x882\narea=948x706\ndensity=270\n",
            "",
        ] {
            assert_eq!(answer(text), None, "{text}");
        }
    }

    #[test]
    fn the_density_is_a_number_or_nothing() {
        assert_eq!(
            density_line("density=216\n").as_deref(),
            Some("density=216\n")
        );
        for bad in ["density=\n", "", "density=2;id\n"] {
            assert_eq!(density_line(bad), None);
        }
    }

    #[test]
    fn only_the_container_of_android_gets_another_share() {
        let dir = std::env::temp_dir().join(format!("carlink-pace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let names = [
            "lxc.payload.waydroid",
            "lxc.payload.waydroid-1",
            "lxc.payload.waydroid-other",
            "system.slice",
        ];
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!set_shares(&dir, true).unwrap(), "no container yet");
        for name in names {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("cpu.weight"), "").unwrap();
        }
        let io = dir.join(names[0]).join("io.weight");
        std::fs::write(&io, "").unwrap();
        let cpu =
            || names.map(|n| std::fs::read_to_string(dir.join(n).join("cpu.weight")).unwrap());
        assert!(set_shares(&dir, true).unwrap());
        assert_eq!(cpu(), ["25", "25", "", ""]);
        assert_eq!(std::fs::read_to_string(&io).unwrap(), "default 25");
        assert!(!dir.join(names[0]).join("io.bfq.weight").exists());
        assert!(set_shares(&dir, false).unwrap());
        assert!(cpu()[0].starts_with("100"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(pace("low;id").is_err());
    }

    #[test]
    fn a_size_is_made_of_plain_numbers() {
        assert!(drawing(WAZE).is_ok());
        for (at, bad) in [
            (0, "1;reboot"),
            (0, "5"),
            (1, "9000"),
            (2, "10"),
            (2, "400"),
            (2, "75; reboot"),
            (2, "-1"),
            (3, "59"),
            (3, "101"),
            (3, "80;id"),
            (3, ""),
        ] {
            let mut args = WAZE;
            args[at] = bad;
            assert!(drawing(args).is_err(), "{at} {bad}");
        }
    }

    /// Runs the script against an Android with this size and density of its own, and
    /// lists the changes.
    #[cfg(unix)]
    fn changes(size: &str, density: &str) -> String {
        let wm = format!(
            "s={size} d={density}\nsettings() {{ :; }}\n\
             wm() {{ case $1.$# in\n\
             size.1) echo 'Physical size: 1920x882'; [ $s = - ] || echo \"Override size: $s\";;\n\
             density.1) echo 'Physical density: 270'; echo \"Override density: $d\";;\n\
             size.2) s=$2; echo \"set $2\";;\n\
             density.2) d=$2; echo \"set $2\";;\n\
             esac; }}\n"
        );
        let script = wm + &area_script(drawing(WAZE).unwrap());
        let out = run_script(Command::new("/bin/sh"), &script, one_call()).unwrap();
        let answer = area_answer(&out.stdout, drawing(WAZE).unwrap());
        assert_eq!(answer.as_deref(), Some("session=1920x882\n"));
        let set = out.stdout.lines().filter(|l| l.starts_with("set "));
        set.collect::<Vec<_>>().join(",")
    }

    #[cfg(unix)]
    #[test]
    fn a_size_is_set_once() {
        assert_eq!(changes("-", "270"), "set 948x706,set 216");
        assert_eq!(changes("948x706", "270"), "set 216");
        assert_eq!(changes("948x706", "216"), "");
    }

    #[test]
    fn the_status_bar_is_quiet_or_android_says_why() {
        assert!(is_quiet("quiet\n", ""));
        assert!(!is_quiet("", "cmd: Can't find service: statusbar"));
        assert!(!is_quiet("Unknown command: send-disable-flag\nquiet\n", ""));
        assert!(!QUIET_BAR.contains("policy_control"));
    }

    #[test]
    fn only_plain_words_leave_the_container() {
        assert_eq!(
            plain_lines("boot=1\n secret text\ncomposer=running\nx=$(id)\nstarts=\n"),
            "boot=1\ncomposer=running\nstarts=\n"
        );
        assert_eq!(container_word("RUNNING\n").as_deref(), Some("RUNNING"));
        assert_eq!(container_word("waydroid doesn't exist\n"), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_state_is_read_by_a_real_shell() {
        let fakes = "getprop() { case $1 in sys.boot_completed) echo 1;; \
                     init.svc.bootanim) echo stopped;; *hwc*) echo restarting;; esac; }\n\
                     service() { [ $2 = window ] && echo 'Service window: found' || \
                     echo 'Service activity: not found'; }\n";
        let run = |more: &str, wait: bool| {
            let script = format!("{fakes}{more}{}", state_script(wait));
            let out = run_script(Command::new("/bin/sh"), &script, one_call()).unwrap();
            plain_lines(&out.stdout)
        };
        let rest = "picture=over\ncomposer=restarting\nflinger=\nstarts=\n\
                    window=found\nactivity=missing\n";
        // This Android does not know the question for its user.
        let unknown = "cmd() { return 1; }\n";
        assert_eq!(run(unknown, false), format!("boot=1\n{rest}"));
        let user = |state: &str| format!("cmd() {{ echo {state}; }}\n");
        for (state, locked) in [
            ("RUNNING_LOCKED", true),
            ("RUNNING_UNLOCKING", true),
            ("RUNNING_UNLOCKED", false),
            ("SHUTDOWN", false),
        ] {
            let line = if locked { "user=locked\n" } else { "" };
            let wanted = format!("boot=1\n{line}{rest}");
            assert_eq!(run(&user(state), false), wanted);
        }
        // It waits inside Android, but not for ever.
        let slow = "sleep() { echo slept=1; }\n".to_owned();
        let waited = run(&(slow.clone() + &user("RUNNING_LOCKED")), true);
        assert!(waited.starts_with("slept=1\n"));
        let at_once = run(&(slow + &user("RUNNING_UNLOCKED")), true);
        assert_eq!(at_once, format!("boot=1\n{rest}"));
    }

    #[test]
    fn only_the_map_apps_lose_a_right_and_android_has_to_say_so() {
        for on in [true, false] {
            let script = quiet_apps_script(on);
            assert_eq!(script.matches("appops set").count(), 1);
            let changed = script.lines().filter_map(|l| l.strip_prefix("let_be "));
            let changed: Vec<&str> = changed.collect();
            assert_eq!(
                changed,
                ["com.google.android.apps.maps $gmaps", "com.waze $waze"]
            );
        }
        assert_eq!(quiet_apps_answer("quiet=on\n", true), Some("quiet=on\n"));
        assert_eq!(quiet_apps_answer("quiet=own\n", false), Some("quiet=own\n"));
        for (text, on) in [("quiet=on\n", false), ("", false), ("quiet=on; id\n", true)] {
            assert_eq!(quiet_apps_answer(text, on), None, "{text}");
        }
    }

    /// An Android whose settings and rights are files. Waze is installed with the file
    /// `waze`; it still starts with `down`, and changes no right with `deaf`.
    #[cfg(unix)]
    struct FakeAndroid(std::path::PathBuf);

    #[cfg(unix)]
    impl FakeAndroid {
        fn new(name: &str) -> Self {
            let name = format!("carlink-quiet-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::write(self.0.join(name), format!("{text}\n")).unwrap();
        }

        fn remove(&self, name: &str) {
            std::fs::remove_file(self.0.join(name)).unwrap();
        }

        fn read(&self, name: &str) -> Option<String> {
            let text = std::fs::read_to_string(self.0.join(name));
            text.ok().map(|t| t.trim().to_owned())
        }

        /// The banners, and the rights of Google Maps and Waze.
        fn now(&self) -> [Option<String>; 3] {
            [BANNERS, GMAPS_PACKAGE, WAZE_PACKAGE].map(|name| self.read(name))
        }

        fn quiet_apps(&self, on: bool) -> Option<&'static str> {
            let fakes = format!(
                "cd '{}' || exit 1\n\
                 pm() {{ [ ! -e down ] && {{ [ \"$2\" != com.waze ] || [ -e waze ]; }}; }}\n\
                 settings() {{ case $1 in\n\
                 get) if [ -e \"$3\" ]; then cat \"$3\"; else echo null; fi;;\n\
                 put) echo \"$4\" >\"$3\";;\n\
                 delete) rm -f \"$3\"; echo 'Deleted 1 rows';;\n\
                 esac; }}\n\
                 cmd() {{ case $2 in\n\
                 set) [ -e deaf ] || echo \"$5\" >\"$3\";;\n\
                 get) if [ -e \"$3\" ]; then echo \"$4: $(cat \"$3\"); time=+1m0s ago\"\n\
                 else echo 'No operations.'; echo 'Default mode: allow'; fi;;\n\
                 esac; }}\n",
                self.0.display()
            );
            let script = fakes + &quiet_apps_script(on);
            let out = run_script(Command::new("/bin/sh"), &script, one_call()).unwrap();
            quiet_apps_answer(&out.stdout, on)
        }
    }

    #[cfg(unix)]
    impl Drop for FakeAndroid {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    const BANNERS: &str = "heads_up_notifications_enabled";

    #[cfg(unix)]
    fn some(words: [&str; 3]) -> [Option<String>; 3] {
        words.map(|w| Some(w.to_owned()))
    }

    #[cfg(unix)]
    #[test]
    fn quiet_apps_can_be_undone() {
        let a = FakeAndroid::new("undone");
        // Android still starts: nothing is written.
        a.write("down", "");
        assert_eq!(a.quiet_apps(true), None);
        assert_eq!(a.read(QUIET_MARK), None);
        a.remove("down");
        assert_eq!(a.quiet_apps(false), Some("quiet=own\n"));
        assert_eq!(a.now(), [None, None, None]);
        // An app that does not take it is told again, and the note stays the first one.
        a.write("deaf", "");
        assert_eq!(a.quiet_apps(true), None);
        a.remove("deaf");
        assert_eq!(a.quiet_apps(true), Some("quiet=on\n"));
        let without_waze = [Some("0".into()), Some("ignore".into()), None];
        assert_eq!(a.now(), without_waze);
        // Waze comes later.
        a.write("waze", "");
        assert_eq!(a.quiet_apps(true), Some("quiet=on\n"));
        assert_eq!(a.now(), some(["0", "ignore", "ignore"]));
        assert_eq!(a.read(QUIET_MARK).as_deref(), Some("1:1:default:default"));
        // One that was not taken back is tried again.
        a.write("deaf", "");
        assert_eq!(a.quiet_apps(false), None);
        a.remove("deaf");
        assert_eq!(a.quiet_apps(false), Some("quiet=off\n"));
        assert_eq!(a.now(), some(["1", "default", "default"]));
        assert_eq!(a.quiet_apps(false), Some("quiet=own\n"));
    }

    #[cfg(unix)]
    #[test]
    fn the_way_back_leads_to_what_the_owner_had_set() {
        let a = FakeAndroid::new("owner");
        a.write("waze", "");
        for before in [
            ["0", "ignore", "default"],
            ["0", "default", "ignore"],
            ["1", "deny", "ignore"],
            ["0", "ignore", "deny"],
        ] {
            for (name, value) in [BANNERS, GMAPS_PACKAGE, WAZE_PACKAGE].iter().zip(before) {
                a.write(name, value);
            }
            // Each start of Android says it again.
            for _ in 0..2 {
                assert_eq!(a.quiet_apps(true), Some("quiet=on\n"));
                assert_eq!(a.now(), some(["0", "ignore", "ignore"]));
            }
            assert_eq!(a.quiet_apps(false), Some("quiet=off\n"));
            assert_eq!(a.now(), some(before));
            assert_eq!(a.read(QUIET_MARK), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_note_without_known_words_leads_to_the_defaults() {
        let a = FakeAndroid::new("note");
        a.write("waze", "");
        for note in ["1", "1:", "1:7:allow; id:$(id)", "1:x:*:?"] {
            a.write(QUIET_MARK, note);
            assert_eq!(a.quiet_apps(true), Some("quiet=on\n"), "{note}");
            assert_eq!(a.quiet_apps(false), Some("quiet=off\n"), "{note}");
            assert_eq!(a.now(), some(["1", "default", "default"]), "{note}");
        }
        a.write(QUIET_MARK, "of somebody else");
        assert_eq!(a.quiet_apps(false), None);
    }
}
