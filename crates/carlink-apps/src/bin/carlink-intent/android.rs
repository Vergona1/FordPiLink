//! The state of Android as a whole: the size of its picture, what the status bar
//! shows, whether Android works, and ending one that does not.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use carlink_apps::android_size::{Drawing, SCALES, ZOOMS};

use super::{WAYDROID_ENV, end, one_call, reply_detail, run_script, shell};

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

/// What the daemon decides from: only states of Android's own parts.
const STATE: &str = "echo \"boot=$(getprop sys.boot_completed)\"\n\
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
/// container that sleeps is not asked: it would not answer.
pub fn state() -> Result<String> {
    // Without a word about the container the daemon takes Android as it is: a tool
    // that is missing here must not end an Android that works.
    let Ok(container) = container_state() else {
        return Ok(String::new());
    };
    let mut answer = format!("container={container}\n");
    if container == "RUNNING" {
        // Without an answer of Android the daemon gets the first line alone.
        if let Ok(out) = shell(STATE, one_call()) {
            answer.push_str(&plain_lines(&out.stdout));
        }
    }
    Ok(answer)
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
        let script = fakes.to_owned() + STATE;
        let out = run_script(Command::new("/bin/sh"), &script, one_call()).unwrap();
        assert_eq!(
            plain_lines(&out.stdout),
            "boot=1\npicture=over\ncomposer=restarting\nflinger=\nstarts=\n\
             window=found\nactivity=missing\n"
        );
    }
}
