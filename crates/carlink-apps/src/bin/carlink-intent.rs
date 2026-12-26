//! Root helper for the Android container (spec 09 section 3.3, spec 06 1.3.7).
//!
//! Installed at `/usr/libexec/carlink-intent` (root-owned, mode 0755) and
//! reachable only through one sudoers line for the `carlink` user. It takes
//! these subcommands and re-validates every argument, because it runs as root:
//!
//! - `fire <waze|gmaps> <uri>`: sends a navigation intent, once. An app that does
//!   not run is started first. Prints `opened`, or `opening` when the app was not
//!   seen in front within 24 s
//! - `open <package>`: brings an installed app to the front of the one Android
//!   window; prints `opened` or `absent`
//! - for Waze both add `pid=<n>` (empty when it did not run) and `ended=...`, how
//!   Android says its last process ended
//! - both add `cold=1` when the app had to be started from nothing
//! - `drawn <package>`: waits up to about 6 s until the app has drawn its first
//!   picture; prints `drawn`, `blank` when it had not, `other` when another app is in
//!   front by then, or `unknown`
//! - `pace <low|normal>`: Android's share of the processor and of the card, low
//!   while the car connects; prints `set`, or `absent` without a container
//! - `store <package>`: the page of an app in Google Play
//! - `stop <package>`: `am force-stop`
//! - `type`: reads one line from stdin and types it with `input text`
//! - `key <enter|backspace>`: `input keyevent`
//! - `music`: whether the Spotify app plays; prints `playing`, `paused` or
//!   `none`, and nothing of what it plays
//! - `music-play`: the play key, only while Android would give it to the Spotify
//!   app; prints `sent` or `absent`
//! - `music-pause`: the pause key, under the same condition; prints `paused` when
//!   that app was playing, `idle` when it was not, or `absent`
//! - `area <width> <height> <percent> <scale>`: the place of Android's picture in its
//!   window, how large everything in it is, and how many per cent of its pixels
//!   Android draws; prints `session=<width>x<height>`, the size of the window
//! - `density`: the density that Android has now; prints `density=<n>`
//! - `quiet-bar`: takes the clock and the icons out of Android's status bar; prints
//!   `quiet`
//! - `quiet-apps <on|off>`: no banners of notifications, and no small floating map of
//!   Google Maps and Waze (and of no other app); `off` takes back what `on` has set.
//!   Prints `quiet=on`, `quiet=off`, or `quiet=own` when nothing was set by us
//! - `android-state [wait]`: the state of the container and of Android's main parts, one
//!   `name=value` in a line; with `wait` when Android has started, or after about 4 s
//! - `android-stop`: ends the container when it is still there after its session;
//!   prints `stopped`
//! - `keep`: lets Waze and Spotify (and no other app) run on while another app is
//!   in front; prints `kept`
//! - `heal-files <waze|gmaps>`: checks the known databases of an app that does not run,
//!   and mends what a power cut has damaged (`files.rs`); prints `<name>=<word>` for each
//!   with `ok`, `saved` (a good copy was kept), `cured` (a damaged cache is gone),
//!   `restored` (the good copy is back), `damaged` (nothing could be done), `missing` or
//!   `unknown`; or only `busy` or `absent`
//! - `look-files <waze|gmaps>`: checks the caches of an app that may run, and changes
//!   nothing; prints `ok`, `damaged`, `changing`, `missing` or `unknown` for each
//! - `keep-files <waze|gmaps>`: makes good copies of the files with a sign-in while the
//!   app may run, and changes nothing of the app; prints `same` (not changed since the
//!   last call), `saved`, `ok`, `poorer` (much is gone, so the copy stays), `damaged`,
//!   `changing`, `missing` or `unknown` for each, and `rest=<s>` when the next call should
//!   wait so long; or only `busy` or `absent`
//! - `heal-files <start|later>`: the same for the small files with a sign-in, a key or
//!   settings of everything else (`others.rs`): `start` before Bluetooth, the network and
//!   `carlinkd` start, `later` before Chromium and Android do. Prints only how often each
//!   word was said, `<kind>.<word>=<n>`; `late` when there was no time
//! - `keep-files others`: the good copies of those files; also `later` for one that was
//!   copied a moment ago, `waits` for the next call, and always `rest=<s>`
//! - `night <yes|no>`: dark or light colours for the apps that follow Android
//! - `location <lat> <lon> <accuracy_m>`: one mock GPS fix through `cmd location`
//! - `companion <ipv4>`: lets our own location app (and no other package)
//!   publish positions, turns Android's location setting on, and starts the
//!   app's service with the address it reads the position from. With the token
//!   of the app link as a line on stdin, the app gets it too, and its own
//!   accessibility service (and no other) is turned on; prints `screen=on`,
//!   `screen=absent` (an app without that service) or `screen=refused`
//! - `companion-off`: takes that service (and no other) out of the ones that are
//!   on, and has the app forget its token; prints `screen=off`, or
//!   `screen=absent` and `screen=refused` as above
//! - `turns <on|off>`: gives our own app (and no other) the right to read
//!   notifications, or takes it away; prints `turns=on`, `turns=off`,
//!   `turns=absent` (an app without that service) or `turns=refused`
//! - `wifi-add`: saves the Wi-Fi network that stands as JSON on stdin; prints `saved`
//! - `wifi-forget <uuid>`: removes a saved Wi-Fi network (and no other connection);
//!   prints `forgotten` or `absent`. Neither of the two can say a password
//! - `has-companion`: prints `yes` or `no`, whether that app is installed
//!
//! The number and length of the arguments are bounded, and `waydroid` runs
//! with a fixed environment: nothing of the caller's reaches it.
//!
//! No shell is ever given caller text: the only script sent to
//! `waydroid shell` is built from values that passed the checks below. Each
//! `waydroid shell` call has a 10 s deadline and is killed, with everything it
//! started, when it expires; a whole `fire` finishes within 24 s, which is below
//! the 27 s the daemon waits for this helper.
//!
//! The helper keeps one marker file (the mock GPS provider exists). It lives
//! in `/run/carlink-intent`, a directory only root can write: the daemon's
//! own `/run/carlink` is writable by the unprivileged user and must never be
//! written to from here.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use carlink_apps::app_link::{LINK_PORT, LinkToken};
use carlink_apps::location_feed::{FEED_PORT, valid_feed_host};
use carlink_apps::uri::check_fire;
use carlink_apps::waydroid::{COMPANION_PACKAGE, valid_package, valid_typed_text};
use carlink_core::nav::NavApp;

#[path = "carlink-intent/android.rs"]
mod android;
#[path = "carlink-intent/files.rs"]
mod files;
#[path = "carlink-intent/wifi.rs"]
mod wifi;

/// The Waydroid executable. Absolute, because this runs as root.
const WAYDROID: &str = "/usr/bin/waydroid";
/// The whole environment `waydroid` gets.
const WAYDROID_ENV: [(&str, &str); 3] = [
    ("PATH", "/usr/sbin:/usr/bin:/sbin:/bin"),
    ("HOME", "/root"),
    ("LANG", "C.UTF-8"),
];
/// Most arguments any subcommand has, its own name included.
const MAX_ARGS: usize = 5;
/// Longest argument: the limit of an intent URI.
const MAX_ARG_BYTES: usize = 2048;
/// Package of Waze.
const WAZE_PACKAGE: &str = "com.waze";
/// Package of Google Maps.
const GMAPS_PACKAGE: &str = "com.google.android.apps.maps";
/// Package of Spotify.
const SPOTIFY_PACKAGE: &str = "com.spotify.music";
/// `FLAG_ACTIVITY_NEW_TASK | FLAG_ACTIVITY_CLEAR_TOP | FLAG_ACTIVITY_SINGLE_TOP`:
/// an app that runs gets the link in the screen it has.
const LAUNCH_FLAGS: &str = "0x34000000";
/// Every `waydroid shell` call is killed after this long.
const SHELL_DEADLINE: Duration = Duration::from_secs(10);
/// Pause between two looks whether an app is in front.
const POLL: Duration = Duration::from_millis(500);
/// Looks in one call of the shell, [`POLL`] apart: about 4 s.
const LOOKS: u32 = 6;
/// After `waydroid` ended its output has to end within this long.
const OUTPUT_GRACE: Duration = Duration::from_millis(500);
/// Largest shell output kept.
const SHELL_CAPTURE: u64 = 64 * 1024;
/// A whole `fire` call finishes within this long.
const FIRE_BUDGET: Duration = Duration::from_secs(24);
/// The look at the app before a `fire` takes no longer than this.
const STATE_LIMIT: Duration = Duration::from_secs(4);
/// What is kept of [`FIRE_BUDGET`] for the link itself. An app that is not in
/// front by then gets it all the same.
const LINK_RESERVE: Duration = Duration::from_secs(8);
/// Our accessibility service, as Android writes it in its settings.
const SCREEN_SERVICE: &str = "org.fordpilink.location/org.fordpilink.location.ScreenService";
/// Our service that reads notifications.
const TURN_LISTENER: &str = "org.fordpilink.location/org.fordpilink.location.TurnListener";
/// Root-only directory for the helper's own state. Never inside the daemon's
/// runtime directory, which the unprivileged user can write.
const MARKER_DIR: &str = "/run/carlink-intent";
/// Marker (inside [`MARKER_DIR`]) that the mock GPS provider was created.
const LOCATION_MARKER: &str = "location-provider";
/// Longest piece of Android's reply put into an error message.
const DETAIL_CHARS: usize = 200;

/// `cmd location` syntax for the mock GPS provider. UNCONFIRMED on Android 13:
/// check the first reply in the log on the truck (see the README).
const LOCATION_ADD: &str = "cmd location providers add-test-provider gps";
const LOCATION_ENABLE: &str = "cmd location providers set-test-provider-enabled gps true";

fn main() {
    match checked_args(std::env::args_os().skip(1)).and_then(|args| run(&args)) {
        Ok(Some(text)) => {
            let _ = std::io::Write::write_all(&mut std::io::stdout(), text.as_bytes());
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("carlink-intent: {e:#}");
            std::process::exit(1);
        }
    }
}

/// The arguments as text, when there are few enough and none is too long.
fn checked_args(args: impl Iterator<Item = OsString>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for arg in args {
        if out.len() == MAX_ARGS {
            bail!("too many arguments");
        }
        match arg.into_string() {
            Ok(text) if text.len() <= MAX_ARG_BYTES => out.push(text),
            Ok(_) => bail!("an argument is too long"),
            Err(_) => bail!("an argument is not UTF-8"),
        }
    }
    Ok(out)
}

fn run(args: &[String]) -> Result<Option<String>> {
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["fire", tag, uri] => fire(tag, uri).map(Some),
        ["open", package] => open(package).map(Some),
        ["drawn", package] => drawn(package).map(Some),
        ["redraw", package] => redraw(package).map(Some),
        ["pace", word] => android::pace(word).map(Some),
        ["store", package] => store(package).map(|()| None),
        ["stop", package] => stop(package).map(|()| None),
        ["type"] => type_from_stdin().map(|()| None),
        ["key", name] => key(name).map(|()| None),
        ["music"] => music().map(|m| Some(format!("{m}\n"))),
        ["music-play"] => music_play().map(Some),
        ["music-pause"] => music_pause().map(|m| Some(format!("{m}\n"))),
        ["density"] => android::density_now().map(Some),
        ["quiet-bar"] => android::quiet_bar().map(Some),
        ["quiet-apps", "on"] => android::quiet_apps(true).map(Some),
        ["quiet-apps", "off"] => android::quiet_apps(false).map(Some),
        ["android-state"] => android::state(false).map(Some),
        ["android-state", "wait"] => android::state(true).map(Some),
        ["android-stop"] => android::stop().map(Some),
        ["area", width, height, percent, scale] => {
            android::area([width, height, percent, scale]).map(Some)
        }
        ["keep"] => keep().map(Some),
        ["heal-files", "start"] => files::others::heal(files::others::Part::Start).map(Some),
        ["heal-files", "later"] => files::others::heal(files::others::Part::Later).map(Some),
        ["keep-files", "others"] => files::others::keep().map(Some),
        ["heal-files", tag] => files::heal(app_of(tag)?.1).map(Some),
        ["look-files", tag] => files::look(app_of(tag)?.1).map(Some),
        ["keep-files", tag] => files::keep(app_of(tag)?.1).map(Some),
        ["night", dark] => night(dark).map(|()| None),
        ["location", lat, lon, acc] => location(lat, lon, acc).map(Some),
        ["companion", host] => companion(host, std::io::stdin()).map(Some),
        ["companion-off"] => companion_off().map(Some),
        ["turns", "on"] => turns(true).map(Some),
        ["turns", "off"] => turns(false).map(Some),
        ["wifi-add"] => wifi::add(std::io::stdin()).map(Some),
        ["wifi-forget", id] => wifi::forget(id).map(Some),
        ["has-companion"] => has_companion().map(Some),
        _ => bail!(
            "usage: carlink-intent fire <waze|gmaps> <uri> | open <package> | drawn <package> | redraw <package> | pace <low|normal> | store <package> | stop <package> | type | key <enter|backspace> | music | music-play | music-pause | area <width> <height> <percent> <scale> | density | keep | heal-files <waze|gmaps|start|later> | look-files <waze|gmaps> | keep-files <waze|gmaps|others> | night <yes|no> | quiet-bar | quiet-apps <on|off> | android-state [wait] | android-stop | location <lat> <lon> <acc> | companion <ipv4> | companion-off | turns <on|off> | wifi-add | wifi-forget <uuid> | has-companion"
        ),
    }
}

/// Maps the helper's app tag to the navigation app and its package.
fn app_of(tag: &str) -> Result<(NavApp, &'static str)> {
    match tag {
        "waze" => Ok((NavApp::Waze, WAZE_PACKAGE)),
        "gmaps" => Ok((NavApp::GoogleMaps, GMAPS_PACKAGE)),
        other => bail!("unknown navigation app '{other}'"),
    }
}

/// What `fire` needs of the container and of the clock.
trait Android {
    fn shell(&mut self, script: &str, deadline: Instant) -> Result<ShellOutput>;
    fn now(&self) -> Instant;
    fn pause(&mut self, time: Duration);
    /// The daemon still waits for this call.
    fn wanted(&self) -> bool;
}

/// The real one.
struct Container {
    #[cfg(target_os = "linux")]
    parent: Option<rustix::process::Pid>,
}

impl Container {
    fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            parent: rustix::process::getppid(),
        }
    }
}

impl Android for Container {
    fn shell(&mut self, script: &str, deadline: Instant) -> Result<ShellOutput> {
        shell(script, deadline)
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn pause(&mut self, time: Duration) {
        thread::sleep(time);
    }

    /// When the daemon gives up it closes the pipe for our answer: the driver may
    /// have chosen another destination by then. It cannot end `sudo`, which is root.
    fn wanted(&self) -> bool {
        #[cfg(target_os = "linux")]
        return rustix::process::getppid() == self.parent && is_read(std::io::stdout());
        #[cfg(not(target_os = "linux"))]
        true
    }
}

/// `false` when nobody holds the other end of this pipe any more.
#[cfg(target_os = "linux")]
fn is_read(pipe: impl std::os::fd::AsFd) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut fds = [PollFd::new(&pipe, PollFlags::empty())];
    let at_once = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // An error is told without being asked for.
    !matches!(poll(&mut fds, Some(&at_once)), Ok(n) if n > 0)
}

fn fire(tag: &str, uri: &str) -> Result<String> {
    let (app, package) = app_of(tag)?;
    check_fire(app, uri).context("the destination link was refused")?;
    fire_in(&mut Container::new(), package, uri)
}

/// Sends the link once and never again: Waze would ask about a second drive.
fn fire_in(android: &mut dyn Android, package: &str, uri: &str) -> Result<String> {
    let start = android.now();
    let deadline = start + FIRE_BUDGET;
    let state = android.shell(&state_script(package), start + STATE_LIMIT);
    let state = state.unwrap_or_default().stdout;
    let runs = state.lines().any(|l| l.trim() == "running");
    if !runs {
        // An app that is only just starting may lose the link.
        if let Ok(out) = android.shell(&open_script(package)?, deadline)
            && open_answer(&out.stdout, &out.stderr) == Some("absent\n")
        {
            bail!("{package} is not installed");
        }
        wait_resumed(android, package, deadline - LINK_RESERVE);
    }
    if !android.wanted() {
        bail!("nobody waits for this destination any more");
    }
    let (mut taken, mut resumed) = (true, false);
    match android.shell(&link_script(package, uri), deadline) {
        Ok(out) if start_refused(&out.stdout, &out.stderr) => bail!(
            "Android did not accept the destination: {}",
            refusal(&out.stdout, &out.stderr)
        ),
        Ok(out) => resumed = says_resumed(&out),
        // It may have arrived all the same.
        Err(e) if e.is::<NoAnswer>() => taken = false,
        Err(e) => return Err(e),
    }
    if !resumed {
        resumed = wait_resumed(android, package, deadline);
    }
    let answer = if taken && resumed {
        "opened"
    } else {
        "opening"
    };
    let cold = if runs { "" } else { COLD };
    Ok(format!("{answer}\n{cold}{}", process_note(&state)))
}

/// Waits until the app is in front. `false` when it was not until then.
fn wait_resumed(android: &mut dyn Android, package: &str, until: Instant) -> bool {
    let script = format!("{}exit\n", wait_lines(package));
    while android.now() < until {
        let asked = android.now();
        if android
            .shell(&script, until)
            .is_ok_and(|o| says_resumed(&o))
        {
            return true;
        }
        if android.now().duration_since(asked) < POLL {
            android.pause(POLL);
        }
    }
    false
}

fn says_resumed(out: &ShellOutput) -> bool {
    out.stdout.lines().any(|l| l.trim() == "resumed")
}

/// Prints `resumed` as soon as the app is the one in front. The looks are made
/// inside Android: each start of `waydroid shell` costs the Pi much more.
fn wait_lines(package: &str) -> String {
    format!(
        "n=0\n\
         while [ $n -lt {LOOKS} ]; do\n\
         if dumpsys activity activities | grep -E 'mResumedActivity|topResumedActivity' | grep -F ' {package}/' >/dev/null; then\n\
         echo resumed; break\n\
         fi\n\
         sleep 0.5\n\
         n=$((n + 1))\n\
         done\n"
    )
}

/// The charset gate in `check_fire` excludes quotes, spaces and shell
/// metacharacters, so single-quoting the URI is safe.
fn link_script(package: &str, uri: &str) -> String {
    format!(
        "{ONE_WINDOW}\
         am start -a android.intent.action.VIEW -d '{uri}' -p {package} -f {LAUNCH_FLAGS}\n\
         {}exit\n",
        wait_lines(package)
    )
}

/// Prints `running` when the app has a process and a screen.
fn state_script(package: &str) -> String {
    format!(
        "{}\
         if [ -n \"$(pidof {package})\" ] && dumpsys activity activities | grep 'ActivityRecord{{' | grep -F ' {package}/' >/dev/null; then\n\
         echo running\n\
         fi\nexit\n",
        process_lines(package)
    )
}

/// Which process Waze has and how its last one ended. Nothing for other apps.
fn process_lines(package: &str) -> String {
    pid_line(package) + &exit_lines(package)
}

fn pid_line(package: &str) -> String {
    if package != WAZE_PACKAGE {
        return String::new();
    }
    format!("echo \"pid=$(pidof {package})\"\n")
}

fn exit_lines(package: &str) -> String {
    if package != WAZE_PACKAGE {
        return String::new();
    }
    format!(
        "dumpsys activity exit-info {package} | grep -E -m 2 'timestamp=|reason=' | sed 's/^ */exit: /'\n"
    )
}

/// What [`process_lines`] printed, in two lines for the daemon. Only the time,
/// the process number and Android's reason: nothing an app has written.
fn process_note(stdout: &str) -> String {
    let mut lines = stdout.lines().map(str::trim);
    let Some(pid) = lines.find_map(|l| l.strip_prefix("pid=")) else {
        return String::new();
    };
    let pid: String = pid.chars().take_while(char::is_ascii_digit).collect();
    let part = |from: &str, to: &str| {
        let exits = stdout.lines().filter(|l| l.starts_with("exit: "));
        let line = exits
            .filter_map(|l| l.find(from).map(|at| &l[at..]))
            .next()?;
        let end = line.find(to).unwrap_or(line.len());
        let plain = |c: &char| c.is_ascii_alphanumeric() || " =()-:._".contains(*c);
        let text: String = line[..end].chars().filter(plain).take(80).collect();
        Some(text)
    };
    let mut note = format!("pid={pid}\n");
    if let (Some(at), Some(why)) = (part("timestamp=", " realUid="), part("reason=", " status=")) {
        let at = at.trim_start_matches("timestamp=");
        note.push_str(&format!("ended={at} {why}\n"));
    }
    note
}

/// What `am start` said itself, without the line that repeats the intent: a
/// destination may be called "Error".
fn said(stdout: &str) -> String {
    let ours = ["Starting:", "exit: ", "pid=", "cold=", "resumed"];
    let own = |l: &&str| !ours.iter().any(|o| l.trim_start().starts_with(o));
    stdout.lines().filter(own).collect::<Vec<_>>().join("\n")
}

/// `true` when `am start` did not start anything.
fn start_refused(stdout: &str, stderr: &str) -> bool {
    !stdout.contains("Starting:") || location_refused(&said(stdout), stderr)
}

/// Android's words about it, for the log: without the destination.
fn refusal(stdout: &str, stderr: &str) -> String {
    let words = reply_detail(&said(stdout), stderr);
    words.split(" { ").next().unwrap_or_default().to_owned()
}

/// The deadline of a single-command call.
fn one_call() -> Instant {
    Instant::now() + SHELL_DEADLINE
}

/// All of Android in one window. `waydroid app launch` would give each app a
/// window of its own: creating it can hang Waydroid's composer until the screen
/// is touched, and the window of the app before takes the focus back.
/// Android's own bars are hidden: an app gets the whole picture, and the dock
/// has the Back button.
const ONE_WINDOW: &str = "setprop waydroid.active_apps Waydroid\n\
                          settings put secure immersive_mode_confirmations confirmed\n\
                          settings put global policy_control immersive.full=*\n";

/// The app had no process: it shows nothing until it has drawn.
const COLD: &str = "cold=1\n";

fn is_cold(stdout: &str) -> bool {
    stdout.lines().any(|l| l.trim() == COLD.trim())
}

/// How the first screen of an app is asked for.
const LAUNCHER: &str = "-a android.intent.action.MAIN -c android.intent.category.LAUNCHER";

fn open(package: &str) -> Result<String> {
    let out = shell(&open_script(package)?, one_call())?;
    let answer = open_answer(&out.stdout, &out.stderr);
    let answer = answer.with_context(|| {
        format!(
            "Android did not open the app: {}",
            reply_detail(&said(&out.stdout), &out.stderr)
        )
    })?;
    let cold = is_cold(&out.stdout);
    let cold = if cold { COLD } else { "" };
    Ok(format!("{answer}{cold}{}", process_note(&out.stdout)))
}

fn open_script(package: &str) -> Result<String> {
    if !valid_package(package) {
        bail!("not an Android package name");
    }
    let start = LAUNCHER;
    Ok(format!(
        "{}[ -n \"$(pidof {package})\" ] || echo cold=1\n\
         {ONE_WINDOW}\
         c=$(cmd package resolve-activity --brief {start} {package} | tail -n 1)\n\
         case \"$c\" in\n\
         {package}/*) am start {start} -f 0x10200000 -n \"$c\";;\n\
         *) echo \"none: $c\";;\n\
         esac\n{}exit\n",
        pid_line(package),
        // Last: the driver waits for the app.
        exit_lines(package)
    ))
}

/// `None` while Android still starts, or when it refused.
fn open_answer(stdout: &str, stderr: &str) -> Option<&'static str> {
    if stdout.contains("none: No activity found") {
        Some("absent\n")
    } else if !start_refused(stdout, stderr) {
        Some("opened\n")
    } else {
        None
    }
}

/// How often it is looked whether an app has drawn, half a second apart. Under load a
/// look takes long, and all of them have to fit into [`SHELL_DEADLINE`].
const DRAWN_LOOKS: u32 = 8;

/// Hides an app and shows it again, so that Android gives it a new surface to draw on.
/// `redrawn`; `other` when another app is in front and nothing was done; `hidden` when
/// the app did not come back.
fn redraw(package: &str) -> Result<String> {
    let out = shell(&redraw_script(package)?, one_call())?;
    Ok(format!("{}\n", redraw_answer(&out.stdout)))
}

fn redraw_answer(stdout: &str) -> &'static str {
    let said = |word: &&str| stdout.lines().any(|l| l.trim() == *word);
    // No word at all: it may have broken off after Home.
    ["redrawn", "other"]
        .into_iter()
        .find(said)
        .unwrap_or("hidden")
}

/// Its process goes on, and with it a route: this is what a press on Home and a tap on
/// the app do. The app is started like in [`open_script`], or it could be another task.
fn redraw_script(package: &str) -> Result<String> {
    if !valid_package(package) {
        bail!("not an Android package name");
    }
    Ok(format!(
        "front() {{\n\
         case \"$(dumpsys activity activities | grep -m 1 -E 'mResumedActivity|topResumedActivity')\" in\n\
         *' {package}/'*) return 0;;\n\
         esac\n\
         return 1\n\
         }}\n\
         front || {{ echo other; exit 0; }}\n\
         c=$(cmd package resolve-activity --brief {LAUNCHER} {package} | tail -n 1)\n\
         case \"$c\" in\n\
         {package}/*) ;;\n\
         *) echo other; exit 0;;\n\
         esac\n\
         am start -a android.intent.action.MAIN -c android.intent.category.HOME >/dev/null\n\
         n=0\n\
         while [ $n -lt 10 ] && front; do sleep 0.1; n=$((n + 1)); done\n\
         n=0\n\
         while [ $n -lt 3 ]; do\n\
         am start {LAUNCHER} -f 0x10200000 -n \"$c\" >/dev/null\n\
         i=0\n\
         while [ $i -lt 5 ]; do front && {{ echo redrawn; exit 0; }}; sleep 0.1; i=$((i + 1)); done\n\
         n=$((n + 1))\n\
         done\n\
         echo hidden\nexit\n"
    ))
}

/// Waits until an app that was just started has drawn something of its own. Right after
/// a start of Android that took Waze 9 s: the daemon asks again after `blank`.
fn drawn(package: &str) -> Result<String> {
    let out = shell(&drawn_script(package)?, one_call())?;
    Ok(drawn_answer(&out.stdout))
}

/// Android notes for each screen of an app whether all its windows were drawn. Its
/// own starting picture does not count. This is also what `am start -W` waits for;
/// that one waits without end, and only from the start on. An Android that has no
/// such note says `unknown` at once. An app that has ended, or asks something with a
/// screen of another app, is not in front any more: `other`.
fn drawn_script(package: &str) -> Result<String> {
    if !valid_package(package) {
        bail!("not an Android package name");
    }
    let name = package.replace('.', "\\.");
    Ok(format!(
        "n=0\n\
         while [ $n -lt {DRAWN_LOOKS} ]; do\n\
         s=$(dumpsys activity activities | sed -n '/Hist .* {name}\\//,/reportedDrawn=/p')\n\
         case \"$s\" in\n\
         *reportedDrawn=true*) echo drawn; break;;\n\
         *reportedDrawn=*|'') ;;\n\
         *) echo unknown; break;;\n\
         esac\n\
         sleep 0.5\n\
         n=$((n + 1))\n\
         done\n\
         if [ $n -ge {DRAWN_LOOKS} ]; then\n\
         case \"$(dumpsys activity activities | grep -E 'mResumedActivity|topResumedActivity')\" in\n\
         *' {package}/'*) ;;\n\
         *'ActivityRecord{{'*) echo other;;\n\
         esac\n\
         fi\nexit\n"
    ))
}

fn drawn_answer(stdout: &str) -> String {
    let known = ["drawn", "unknown", "other"];
    let word = known
        .into_iter()
        .find(|w| stdout.lines().any(|l| l.trim() == *w));
    format!("{}\n", word.unwrap_or("blank"))
}

fn store(package: &str) -> Result<()> {
    let out = shell(&store_script(package)?, one_call())?;
    if !out.stdout.contains("Starting:") || location_refused(&out.stdout, &out.stderr) {
        bail!("the store did not open");
    }
    Ok(())
}

fn store_script(package: &str) -> Result<String> {
    if !valid_package(package) {
        bail!("not an Android package name");
    }
    Ok(format!(
        "{ONE_WINDOW}am start -a android.intent.action.VIEW -d 'market://details?id={package}' -p com.android.vending\nexit\n"
    ))
}

fn stop(package: &str) -> Result<()> {
    if !valid_package(package) {
        bail!("not an Android package name");
    }
    shell(&format!("am force-stop {package}\nexit\n"), one_call())?;
    Ok(())
}

/// Reads one line of text from stdin (at most 200 characters are kept).
fn type_from_stdin() -> Result<()> {
    let mut line = String::new();
    let mut reader = BufReader::new(std::io::stdin().take(256));
    reader
        .read_line(&mut line)
        .context("could not read the text to type")?;
    let text = line.trim_end_matches(['\r', '\n']);
    type_text(text)
}

fn type_text(text: &str) -> Result<()> {
    if !valid_typed_text(text) {
        bail!("text contains characters that cannot be typed");
    }
    shell(&typing_script(text), one_call())?;
    Ok(())
}

/// The script that types `text`. Every piece stands in single quotes, and a
/// quote in the text ends them, comes escaped and opens them again.
fn typing_script(text: &str) -> String {
    let mut script = String::new();
    // `input text` reads %s as a space, so a real "%s" is typed in two pieces.
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.find("%s").map_or(rest.len(), |at| at + 1);
        let (piece, later) = rest.split_at(end);
        let piece = piece.replace('\'', "'\\''").replace(' ', "%s");
        script.push_str(&format!("input text '{piece}'\n"));
        rest = later;
    }
    script + "exit\n"
}

/// The apps that go on behind another one. Fixed: a caller must not be able to
/// lift Android's limits for other apps.
fn keep() -> Result<String> {
    let out = shell(&keep_script(), one_call())?;
    if out.stdout.lines().any(|l| l.trim() == "kept") {
        return Ok("kept\n".to_owned());
    }
    bail!(
        "Android does not take the settings yet: {}",
        reply_detail(&out.stdout, &out.stderr)
    )
}

/// Not asleep, not restricted, and not put aside as unused.
fn keep_script() -> String {
    format!(
        "pm path android >/dev/null || exit\n\
         for p in {WAZE_PACKAGE} {SPOTIFY_PACKAGE}; do\n\
         pm path $p >/dev/null || continue\n\
         cmd deviceidle whitelist +$p >/dev/null\n\
         cmd appops set $p RUN_ANY_IN_BACKGROUND allow\n\
         am set-standby-bucket $p active\n\
         done\necho kept\nexit\n"
    )
}

/// The two commands there are; the word of the caller is not used.
fn night_script(dark: &str) -> Result<&'static str> {
    match dark {
        "yes" => Ok("cmd uimode night yes\nexit\n"),
        "no" => Ok("cmd uimode night no\nexit\n"),
        _ => bail!("night is yes or no"),
    }
}

fn night(dark: &str) -> Result<()> {
    let out = shell(night_script(dark)?, one_call())?;
    if night_taken(&out.stdout, dark) {
        return Ok(());
    }
    bail!(
        "Android did not take the colours: {}",
        reply_detail(&out.stdout, &out.stderr)
    )
}

/// Android answers with what it has now: `Night mode: yes`. While it starts it
/// says something else.
fn night_taken(stdout: &str, dark: &str) -> bool {
    let mut lines = stdout.lines();
    lines.any(|l| l.trim().strip_prefix("Night mode: ") == Some(dark))
}

fn key(name: &str) -> Result<()> {
    let code = match name {
        "enter" => 66,
        "backspace" => 67,
        other => bail!("unknown key '{other}'"),
    };
    shell(&format!("input keyevent {code}\nexit\n"), one_call())?;
    Ok(())
}

/// Android's list of players, without the lines that name a song.
/// UNCONFIRMED on the Pi: the lines are those of Android 13.
const SESSIONS: &str = "dumpsys media_session | grep -E \
    '^ *(package=|state=|Media button session is |Last MediaButtonReceiver: )'";

fn music() -> Result<&'static str> {
    let out = shell(&format!("{SESSIONS}\nexit\n"), one_call())?;
    Ok(music_state(&out.stdout))
}

/// What the player of Spotify does. Each player has a line with its package and
/// after it one with its state: `state=PlaybackState {state=3, position=...`,
/// with the name beside the number on newer Androids.
fn music_state(stdout: &str) -> &'static str {
    let (mut ours, mut found) = (false, "none");
    for line in stdout.lines().map(str::trim) {
        if let Some(package) = line.strip_prefix("package=") {
            ours = package == SPOTIFY_PACKAGE;
        } else if let Some((_, state)) = line.split_once("PlaybackState {state=")
            && ours
        {
            let state = state.split([',', ' ', '}']).next().unwrap_or_default();
            let digits: String = state.chars().filter(char::is_ascii_digit).collect();
            match digits.as_str() {
                // Playing, and buffering on the way there.
                "3" | "6" => return "playing",
                "0" | "" => {}
                _ => found = "paused",
            }
        }
    }
    found
}

/// Another player must not start in place of Spotify, so Android is asked first
/// who gets the key.
fn music_play() -> Result<String> {
    let out = shell(&music_play_script(), one_call())?;
    match out.stdout.lines().map(str::trim).find(|l| !l.is_empty()) {
        Some("sent") => Ok("sent\n".to_owned()),
        Some("absent") => Ok("absent\n".to_owned()),
        _ => bail!("Android did not tell which player gets the key"),
    }
}

/// Until something has played since the start of Android, no player has the key.
/// Then the one that had it last gets it.
fn music_play_script() -> String {
    let package = SPOTIFY_PACKAGE.replace('.', "\\.");
    format!(
        "list=$({SESSIONS})\n\
         who=other\n\
         case \"$list\" in\n\
         *'Media button session is {SPOTIFY_PACKAGE}/'*) who=spotify ;;\n\
         *'Media button session is null'*)\n\
         echo \"$list\" | grep -E 'Last MediaButtonReceiver: .*[ {{=]{package}[/ }}]' >/dev/null &&\n\
         who=spotify ;;\n\
         esac\n\
         if [ $who = spotify ]; then input keyevent 126 && echo sent; else echo absent; fi\n\
         exit\n"
    )
}

/// The answer tells whether Spotify played before the key, so that nobody starts
/// music that the driver had stopped.
fn music_pause() -> Result<&'static str> {
    let out = shell(&music_pause_script(), one_call())?;
    Ok(pause_answer(&out.stdout))
}

fn music_pause_script() -> String {
    format!(
        "list=$({SESSIONS})\n\
         echo \"$list\"\n\
         case \"$list\" in\n\
         *'Media button session is {SPOTIFY_PACKAGE}/'*) input keyevent 127 && echo sent ;;\n\
         esac\nexit\n"
    )
}

fn pause_answer(stdout: &str) -> &'static str {
    let sent = stdout.lines().any(|l| l.trim() == "sent");
    let has_state = ["PlaybackState {state=", "state=null"]
        .iter()
        .any(|sign| stdout.contains(sign));
    match music_state(stdout) {
        "playing" if sent => "paused",
        "playing" => "absent",
        // The key went out and nobody knows whether the music played.
        _ if sent && !has_state => "unread",
        _ => "idle",
    }
}

/// `true` when Android's reply to the mock-location script says the command
/// was not carried out. `cmd location` reports errors on stderr and
/// `waydroid shell` still exits 0 (the script ends with `exit`), so both
/// streams are read. Matching ignores letter case.
fn location_refused(stdout: &str, stderr: &str) -> bool {
    const SIGNS: [&str; 4] = ["error", "exception", "unknown command", "usage:"];
    [stdout, stderr].iter().any(|text| {
        let lower = text.to_ascii_lowercase();
        SIGNS.iter().any(|sign| lower.contains(sign))
    })
}

/// The first [`DETAIL_CHARS`] printable characters of Android's reply
/// (stderr first, stdout when stderr is empty), for the error text.
fn reply_detail(stdout: &str, stderr: &str) -> String {
    let source = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    source
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(DETAIL_CHARS)
        .collect()
}

/// Makes sure `dir` exists as a real directory (not a symlink) owned by
/// `owner_uid` and writable by nobody else. It is created with mode 0700
/// when missing; its parent is never created.
#[cfg(unix)]
fn ensure_private_dir(dir: &Path, owner_uid: u32) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() || meta.uid() != owner_uid || meta.mode() & 0o022 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "marker directory is not a private root directory",
        ));
    }
    Ok(())
}

/// The helper only runs on the Pi; elsewhere there is no private directory.
#[cfg(not(unix))]
fn ensure_private_dir(_dir: &Path, _owner_uid: u32) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the marker directory needs a Unix host",
    ))
}

/// Path of the provider marker when the marker directory is safe to use.
/// `None` means "do not trust or write any marker": the provider is then
/// set up again on every call, which is slower but always correct.
fn marker_path() -> Option<PathBuf> {
    let dir = Path::new(MARKER_DIR);
    match ensure_private_dir(dir, 0) {
        Ok(()) => Some(dir.join(LOCATION_MARKER)),
        Err(e) => {
            eprintln!(
                "carlink-intent: no marker directory ({e}); provider is set up on every call"
            );
            None
        }
    }
}

/// `true` when the marker is a regular file (a symlink does not count).
fn marker_present(marker: &Path) -> bool {
    std::fs::symlink_metadata(marker).is_ok_and(|m| m.file_type().is_file())
}

/// Creates the marker. `create_new` is `O_CREAT | O_EXCL`, which never
/// follows a symlink and never truncates an existing file.
fn write_marker(marker: &Path) -> std::io::Result<()> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// The script for one fix; `with_setup` first creates and enables the provider.
fn location_script(lat: f64, lon: f64, acc: f64, with_setup: bool) -> String {
    let mut script = String::new();
    if with_setup {
        script.push_str(LOCATION_ADD);
        script.push('\n');
        script.push_str(LOCATION_ENABLE);
        script.push('\n');
    }
    script.push_str(&format!(
        "cmd location providers set-test-provider-location gps --location {lat:.6},{lon:.6} --accuracy {acc:.1}\nexit\n"
    ));
    script
}

/// One mock GPS fix. The provider is created once (marker file); a refused
/// fix removes the marker, so the next call creates the provider again (it
/// disappears when the Waydroid session restarts).
fn location(lat: &str, lon: &str, acc: &str) -> Result<String> {
    let lat: f64 = lat.parse().context("latitude is not a number")?;
    let lon: f64 = lon.parse().context("longitude is not a number")?;
    let acc: f64 = acc.parse().context("accuracy is not a number")?;
    if !(lat.is_finite() && (-90.0..=90.0).contains(&lat)) {
        bail!("latitude out of range");
    }
    if !(lon.is_finite() && (-180.0..=180.0).contains(&lon)) {
        bail!("longitude out of range");
    }
    if !(acc.is_finite() && (1.0..=1000.0).contains(&acc)) {
        bail!("accuracy out of range");
    }
    let marker = marker_path();
    let provider_exists = marker.as_deref().is_some_and(marker_present);
    let script = location_script(lat, lon, acc, !provider_exists);
    let forget = |marker: &Option<PathBuf>| {
        if let Some(m) = marker {
            let _ = std::fs::remove_file(m);
        }
    };
    let out = match shell(&script, one_call()) {
        Ok(out) => out,
        Err(e) => {
            forget(&marker);
            return Err(e);
        }
    };
    if location_refused(&out.stdout, &out.stderr) {
        // The provider is gone (session restart) or the syntax is wrong for
        // this Android: create the provider again next time, and say what
        // Android answered.
        forget(&marker);
        bail!(
            "Android refused the mock location: {}",
            reply_detail(&out.stdout, &out.stderr)
        );
    }
    if let Some(m) = marker.as_deref()
        && let Err(e) = write_marker(m)
    {
        eprintln!("carlink-intent: marker not written ({e})");
    }
    Ok(out.stdout)
}

/// The script that lets our location app work and starts it.
fn companion_script(feed: Ipv4Addr, token: Option<&LinkToken>) -> String {
    let link = token.map_or_else(String::new, |t| {
        let token = t.reveal();
        format!(" --es control_token {token} --ei control_port {LINK_PORT}")
    });
    format!(
        "appops set {COMPANION_PACKAGE} android:mock_location allow\n\
         settings put secure location_mode 3\n\
         am start-foreground-service -n {COMPANION_PACKAGE}/.FeedService --es host {feed} --ei port {FEED_PORT}{link}\nexit\n"
    )
}

/// The script that turns our accessibility service on. The list may name
/// services of other apps: they stay, and a list that cannot be read is not
/// written.
fn screen_script() -> String {
    format!(
        "if ! dumpsys package {COMPANION_PACKAGE} | grep ScreenService >/dev/null; then\n\
         echo screen=absent; exit 0\n\
         fi\n\
         on=$(settings get secure enabled_accessibility_services) || {{ echo screen=refused; exit 0; }}\n\
         case \"$on\" in\n\
         null) on=;;\n\
         esac\n\
         case \":$on:\" in\n\
         *:{SCREEN_SERVICE}:*|*:{COMPANION_PACKAGE}/.ScreenService:*) ;;\n\
         *) settings put secure enabled_accessibility_services \"${{on:+$on:}}{SCREEN_SERVICE}\";;\n\
         esac\n\
         settings put secure accessibility_enabled 1\n\
         case \":$(settings get secure enabled_accessibility_services):\" in\n\
         *:{SCREEN_SERVICE}:*|*:{COMPANION_PACKAGE}/.ScreenService:*) echo screen=on;;\n\
         *) echo screen=refused;;\n\
         esac\nexit\n"
    )
}

/// The script that takes our accessibility service off the list again. Other
/// services stay on it. The app is told to forget its token only when it has
/// that service: an older one does not know the word.
fn screen_off_script() -> String {
    format!(
        "if ! dumpsys package {COMPANION_PACKAGE} | grep ScreenService >/dev/null; then\n\
         echo screen=absent; exit 0\n\
         fi\n\
         on=$(settings get secure enabled_accessibility_services) || {{ echo screen=refused; exit 0; }}\n\
         set -f\n\
         left= found=\n\
         IFS=:\n\
         for s in $on; do\n\
         case \"$s\" in\n\
         {SCREEN_SERVICE}|{COMPANION_PACKAGE}/.ScreenService) found=1;;\n\
         ''|null) ;;\n\
         *) left=\"${{left:+$left:}}$s\";;\n\
         esac\n\
         done\n\
         unset IFS\n\
         if [ -n \"$found\" ] && [ -n \"$left\" ]; then\n\
         settings put secure enabled_accessibility_services \"$left\"\n\
         elif [ -n \"$found\" ]; then\n\
         settings delete secure enabled_accessibility_services >/dev/null\n\
         settings put secure accessibility_enabled 0\n\
         fi\n\
         am start-foreground-service -n {COMPANION_PACKAGE}/.FeedService --ez control_off true >/dev/null\n\
         case \":$(settings get secure enabled_accessibility_services):\" in\n\
         *:{SCREEN_SERVICE}:*|*:{COMPANION_PACKAGE}/.ScreenService:*) echo screen=refused;;\n\
         *) echo screen=off;;\n\
         esac\nexit\n"
    )
}

/// Takes back what [`companion`] has switched on.
fn companion_off() -> Result<String> {
    let out = shell(&screen_off_script(), one_call())?;
    Ok(screen_answer(&out.stdout).to_owned())
}

/// The script that gives or takes the right to read notifications. `cmd
/// notification` changes only the service it is told; Android writes the list
/// of all a moment later. The right is taken away without a look at that list:
/// were it not up to date, the right would stay. UNCONFIRMED on the Android of the container.
fn turns_script(on: bool) -> String {
    let (first, command, there, gone) = if on {
        ("look", "allow_listener", "echo turns=on; exit 0", ":")
    } else {
        (":", "disallow_listener", ":", "echo turns=off; exit 0")
    };
    format!(
        "if ! dumpsys package {COMPANION_PACKAGE} | grep TurnListener >/dev/null; then\n\
         echo turns=absent; exit 0\n\
         fi\n\
         look() {{\n\
         on=$(settings get secure enabled_notification_listeners) || return\n\
         case \":$on:\" in\n\
         *:{TURN_LISTENER}:*|*:{COMPANION_PACKAGE}/.TurnListener:*) {there};;\n\
         *) {gone};;\n\
         esac\n\
         }}\n\
         {first}\n\
         cmd notification {command} {TURN_LISTENER} >/dev/null 2>&1\n\
         for i in 1 2 3; do\n\
         look\n\
         sleep 1\n\
         done\n\
         echo turns=refused\nexit\n"
    )
}

fn turns(on: bool) -> Result<String> {
    let out = shell(&turns_script(on), one_call())?;
    Ok(turns_answer(&out.stdout).to_owned())
}

fn turns_answer(stdout: &str) -> &'static str {
    match stdout.trim() {
        "turns=on" => "turns=on\n",
        "turns=off" => "turns=off\n",
        "turns=absent" => "turns=absent\n",
        _ => "turns=refused\n",
    }
}

fn screen_answer(stdout: &str) -> &'static str {
    match stdout.trim() {
        "screen=on" => "screen=on\n",
        "screen=off" => "screen=off\n",
        "screen=absent" => "screen=absent\n",
        _ => "screen=refused\n",
    }
}

/// The token on stdin: a line of exactly 64 hex digits, or nothing at all.
fn token_from(input: impl Read) -> Result<Option<LinkToken>> {
    let mut line = String::new();
    BufReader::new(input.take(80))
        .read_line(&mut line)
        .context("could not read the token")?;
    match line.trim_end_matches(['\r', '\n']) {
        "" => Ok(None),
        text => LinkToken::parse(text).map(Some).context("not a token"),
    }
}

/// Starts our location app. The package is fixed: a caller must not be able
/// to give another app the right to publish positions or to read the screen.
fn companion(host: &str, input: impl Read) -> Result<String> {
    let feed: Ipv4Addr = host.parse().context("not an IPv4 address")?;
    if !valid_feed_host(feed) {
        bail!("not an address of the container network");
    }
    let token = token_from(input)?;
    let deadline = Instant::now() + FIRE_BUDGET;
    let started = shell(&companion_script(feed, token.as_ref()), deadline).and_then(|out| {
        if location_refused(&out.stdout, &out.stderr) {
            bail!(
                "Android refused the location app: {}",
                reply_detail(&out.stdout, &out.stderr)
            );
        }
        Ok(())
    });
    let Some(token) = token else {
        return started.map(|()| String::new());
    };
    if let Err(e) = started {
        bail!(without_token(&format!("{e:#}"), &token));
    }
    // The position does not depend on this one.
    let out = shell(&screen_script(), deadline).unwrap_or_default();
    Ok(screen_answer(&out.stdout).to_owned())
}

/// An error text for the log. Android may quote the command, and may cut it.
fn without_token(text: &str, token: &LinkToken) -> String {
    if text.contains(&token.reveal()[..8]) {
        return "Android refused the location app".to_owned();
    }
    text.to_owned()
}

/// Whether our location app is installed. It has no icon, so `waydroid app
/// list` never names it.
fn has_companion() -> Result<String> {
    let script = format!("pm path {COMPANION_PACKAGE}\necho asked=$?\nexit\n");
    let out = shell(&script, one_call())?;
    let answer = companion_answer(&out.stdout, &out.stderr);
    answer.map(str::to_owned).with_context(|| {
        format!(
            "Android did not say which apps it has: {}",
            reply_detail(&out.stdout, &out.stderr)
        )
    })
}

/// `None` while Android still starts: then `pm` finds no package service.
fn companion_answer(stdout: &str, stderr: &str) -> Option<&'static str> {
    if stdout.contains("package:") {
        return Some("yes\n");
    }
    // An app that is not there: status 1, and not a word.
    (stdout.trim() == "asked=1" && stderr.trim().is_empty()).then_some("no\n")
}

/// What a script printed.
#[derive(Debug, Default)]
struct ShellOutput {
    stdout: String,
    stderr: String,
}

/// A script was ended before it had answered: what it did is not known.
#[derive(Debug, thiserror::Error)]
#[error("waydroid shell did not answer in time")]
struct NoAnswer;

/// Runs a fixed script inside the container and returns both output streams.
/// The call is killed at `deadline`, and never runs longer than
/// [`SHELL_DEADLINE`].
fn shell(script: &str, deadline: Instant) -> Result<ShellOutput> {
    let mut command = Command::new(WAYDROID);
    command.arg("shell").env_clear().envs(WAYDROID_ENV);
    run_script(command, script, deadline)
}

fn run_script(mut command: Command, script: &str, deadline: Instant) -> Result<ShellOutput> {
    let deadline = deadline.min(Instant::now() + SHELL_DEADLINE);
    if Instant::now() >= deadline {
        bail!("no time left for waydroid shell");
    }
    // A group of its own, so that `end` reaches what `waydroid` starts.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not start waydroid")?;
    let stdin = child.stdin.take();
    if let Some(mut stdin) = stdin
        && let Err(e) = stdin.write_all(script.as_bytes())
    {
        end(&mut child);
        return Err(e).context("could not send the command to waydroid");
    }
    // Drain the pipes on their own threads so a chatty child cannot block.
    let stdout = read_aside(child.stdout.take());
    let stderr = read_aside(child.stderr.take());

    let status = loop {
        if let Some(status) = child.try_wait().context("waydroid did not finish")? {
            break status;
        }
        if Instant::now() >= deadline {
            end(&mut child);
            bail!(NoAnswer);
        }
        thread::sleep(Duration::from_millis(50));
    };
    // Something that `waydroid` left behind may still hold the pipes open.
    let (Ok(stdout), Ok(stderr)) = (
        stdout.recv_timeout(OUTPUT_GRACE),
        stderr.recv_timeout(OUTPUT_GRACE),
    ) else {
        end(&mut child);
        bail!("the output of waydroid shell did not end");
    };
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    if !status.success() {
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!("waydroid shell failed");
        }
        bail!(
            "waydroid shell failed: {}",
            detail.chars().take(DETAIL_CHARS).collect::<String>()
        );
    }
    Ok(ShellOutput {
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr,
    })
}

/// Kills the child and everything in its process group. `waydroid shell` is
/// a wrapper: without the group its `lxc-attach` would stay behind as root,
/// one more for every call to a container that hangs.
fn end(child: &mut Child) {
    #[cfg(target_os = "linux")]
    if let Some(group) = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Reads a pipe on its own thread; see [`read_capped`].
fn read_aside<R: Read + Send + 'static>(pipe: Option<R>) -> Receiver<Vec<u8>> {
    let (done, output) = channel();
    thread::spawn(move || {
        let _ = done.send(read_capped(pipe));
    });
    output
}

/// Keeps the first [`SHELL_CAPTURE`] bytes and discards the rest, so the
/// child never blocks on a full pipe.
fn read_capped<R: Read>(pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(pipe) = pipe {
        let mut head = pipe.take(SHELL_CAPTURE);
        let _ = head.read_to_end(&mut buf);
        let mut rest = head.into_inner();
        let _ = std::io::copy(&mut rest, &mut std::io::sink());
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_is_hidden_and_shown_only_while_it_is_in_front() {
        let script = redraw_script("com.waze").unwrap();
        let at = |part: &str| script.find(part).expect(part);
        assert!(at("front || { echo other; exit 0; }") < at("category.HOME"));
        assert!(at("category.HOME") < at("-n \"$c\""));
        // More than one try to come back, and the truth about it.
        assert!(at("-lt 3") < at("-n \"$c\"") && at("-n \"$c\"") < at("echo redrawn"));
        for (said, word) in [
            ("redrawn\n", "redrawn"),
            ("other\n", "other"),
            ("hidden\n", "hidden"),
            ("", "hidden"),
        ] {
            assert_eq!(redraw_answer(said), word);
        }
        // The process stays, and the route in it.
        assert!(!script.contains("force-stop") && !script.contains("kill"));
        assert!(redraw_script("com.waze; reboot").is_err());
    }

    #[test]
    fn an_app_opens_in_the_one_window() {
        let script = open_script("com.waze").unwrap();
        assert!(script.contains("\nsetprop waydroid.active_apps Waydroid\nsettings put "));
        assert!(script.contains("LAUNCHER com.waze | tail"));
        assert!(script.contains("\ncom.waze/*) am start "));
        let start = script.find("am start ").unwrap();
        assert!(script.find("echo \"pid=").unwrap() < start);
        // Nothing slow comes before the app.
        assert!(script.find("exit-info").unwrap() > start);
        assert!(open_script("a.b").unwrap().ends_with("\nesac\nexit\n"));
        let store = store_script("com.waze").unwrap();
        assert!(store.contains("'market://details?id=com.waze' -p"));
        for bad in ["waze", "com.waze;id", "com.$(id)", ""] {
            assert!(open_script(bad).is_err() && store_script(bad).is_err());
        }
    }

    #[test]
    fn an_app_without_a_process_is_told() {
        let script = open_script(SPOTIFY_PACKAGE).unwrap();
        let cold = script.find("echo cold=1").unwrap();
        assert!(cold < script.find("am start").unwrap());
        assert!(is_cold("cold=1\nStarting: Intent { }\n"));
        assert!(!is_cold("Starting: Intent { cold=1 }\n"));
    }

    #[test]
    fn what_an_app_has_drawn_is_one_known_word() {
        assert_eq!(drawn_answer("drawn\n"), "drawn\n");
        assert_eq!(drawn_answer("unknown\n"), "unknown\n");
        assert_eq!(drawn_answer("other\n"), "other\n");
        assert_eq!(drawn_answer("Error: x\n"), "blank\n");
        assert!(drawn_script("com.waze;id").is_err());
        assert!(DRAWN_LOOKS / 2 < SHELL_DEADLINE.as_secs() as u32);
    }

    /// Runs the script against an Android whose activities look like this.
    #[cfg(unix)]
    fn drawn_in(activities: &str) -> String {
        let fakes = format!("sleep() {{ :; }}\ndumpsys() {{ cat <<'E'\n{activities}\nE\n}}\n");
        let script = fakes + &drawn_script("com.spotify.music").unwrap();
        let out = run_script(Command::new("/bin/sh"), &script, one_call()).unwrap();
        drawn_answer(&out.stdout)
    }

    #[cfg(unix)]
    #[test]
    fn only_the_picture_of_the_app_itself_counts() {
        let one = |app: &str, drawn: &str| {
            format!(
                "    * Hist  #0: ActivityRecord{{1a u0 {app}/.Main t7}}\n        \
                 mVisible=true mClientVisible=true reportedDrawn={drawn} reportedVisible=true"
            )
        };
        let (app, other) = ("com.spotify.music", "com.waze");
        assert_eq!(drawn_in(&one(app, "true")), "drawn\n");
        let both = format!("{}\n{}", one(app, "false"), one(other, "true"));
        assert_eq!(drawn_in(&both), "blank\n");
        assert_eq!(drawn_in(&one("com.spotifyxmusic", "true")), "blank\n");
        assert_eq!(drawn_in(""), "blank\n");
        let bare = "    * Hist  #0: ActivityRecord{1a u0 com.spotify.music/.Main t7}";
        assert_eq!(drawn_in(bare), "unknown\n");
        // A question of Android over an app that has drawn nothing.
        let front = |app: &str| format!("  topResumedActivity=ActivityRecord{{1b u0 {app}/.A t8}}");
        let asks = format!("{}\n{}", one(app, "false"), front("com.example.asks"));
        assert_eq!(drawn_in(&asks), "other\n");
        let waits = format!("{}\n{}", one(app, "false"), front(app));
        assert_eq!(drawn_in(&waits), "blank\n");
    }

    #[test]
    fn the_answer_to_an_app_that_opens() {
        let started = "Starting: Intent { cmp=com.waze/.FreeMapAppActivity }\n";
        assert_eq!(open_answer(started, ""), Some("opened\n"));
        let open = "Warning: Activity not started, its current task has been brought to the front";
        assert_eq!(open_answer(started, open), Some("opened\n"));
        let absent = "none: No activity found\n";
        assert_eq!(open_answer(absent, ""), Some("absent\n"));
        assert_eq!(open_answer(started, "Error type 3"), None);
        let starting = "cmd: Can't find service: package";
        assert_eq!(open_answer("none: \n", starting), None);
    }

    #[test]
    fn the_state_of_spotify_is_told_and_nothing_else() {
        let player = |package: &str, state: &str| {
            format!(
                "      package={package}\n      \
                 state=PlaybackState {{state={state}, position=1200, speed=1.0}}\n"
            )
        };
        let of = |parts: &[String]| music_state(&parts.concat());
        let other = player("org.example.radio", "3");
        let spotify = |state: &str| player(SPOTIFY_PACKAGE, state);
        assert_eq!(of(std::slice::from_ref(&other)), "none");
        assert_eq!(of(&[other.clone(), spotify("3")]), "playing");
        assert_eq!(of(&[spotify("PLAYING(3)")]), "playing");
        assert_eq!(of(&[spotify("2"), other]), "paused");
        assert_eq!(of(&[spotify("NONE(0)")]), "none");
        assert_eq!(
            music_state("package=com.spotify.music\nstate=null\n"),
            "none"
        );
        assert_eq!(music_state(""), "none");
    }

    #[test]
    fn the_pause_key_is_only_for_spotify() {
        let script = music_pause_script();
        let check = script.find("session is com.spotify.music/").unwrap();
        assert!(check < script.find("input keyevent 127").unwrap());
        assert_eq!(script.matches("keyevent").count(), 1);
        let list = |state: &str| {
            format!(
                "package=com.spotify.music\nstate=PlaybackState {{state={state}, position=1}}\n"
            )
        };
        assert_eq!(pause_answer(&(list("3") + "sent\n")), "paused");
        assert_eq!(pause_answer(&(list("2") + "sent\n")), "idle");
        assert_eq!(
            pause_answer(&list("3")),
            "absent",
            "another app has the key"
        );
        assert_eq!(pause_answer(""), "idle");
        assert_eq!(pause_answer("package=com.spotify.music\nsent\n"), "unread");
    }

    #[test]
    fn the_play_key_is_only_for_spotify() {
        let script = music_play_script();
        let check = script.find("session is com.spotify.music/").unwrap();
        assert!(check < script.find("input keyevent 126").unwrap());
        assert_eq!(script.matches("keyevent").count(), 1);
        // The lines with a title never leave Android.
        assert!(!SESSIONS.contains("metadata") && !SESSIONS.contains("description"));
        // Without a session the last receiver decides.
        let nobody = script.find("session is null").unwrap();
        let last = script.find("Last MediaButtonReceiver: .*[ {=]com\\.spotify\\.music[/ }]");
        assert!(nobody < last.unwrap());
    }

    #[test]
    fn only_two_fixed_texts_change_the_colours() {
        assert_eq!(night_script("yes").unwrap(), "cmd uimode night yes\nexit\n");
        assert_eq!(night_script("no").unwrap(), "cmd uimode night no\nexit\n");
        for bad in ["", "auto", "YES", "yes ", "no;reboot", "yes\nid"] {
            assert!(night_script(bad).is_err(), "{bad}");
            assert!(run(&["night".into(), bad.into()]).is_err(), "{bad}");
        }
        assert!(run(&["night".into()]).is_err());
        assert!(night_taken("Night mode: yes\n", "yes"));
        for (answer, dark) in [
            ("Night mode: no\n", "yes"),
            ("cmd: Can't find service: uimode\n", "no"),
            ("", "no"),
        ] {
            assert!(!night_taken(answer, dark), "{answer}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pipe_that_was_let_go_is_seen() {
        let (reader, writer) = std::io::pipe().unwrap();
        assert!(is_read(&writer));
        drop(reader);
        assert!(!is_read(&writer));
    }

    #[test]
    fn only_known_tags_map_to_apps() {
        assert_eq!(app_of("waze").unwrap().1, "com.waze");
        assert_eq!(app_of("gmaps").unwrap().1, "com.google.android.apps.maps");
        assert!(app_of("chrome").is_err());
        assert!(app_of("waze;rm").is_err());
    }

    #[test]
    fn usage_errors_are_reported() {
        assert!(run(&[]).is_err());
        assert!(run(&["fire".into(), "waze".into()]).is_err());
        assert!(run(&["stop".into(), "not a package".into()]).is_err());
        assert!(run(&["key".into(), "escape".into()]).is_err());
    }

    #[test]
    fn hostile_uris_never_reach_the_shell() {
        let hostile = "https://waze.com/ul?ll=1%2C2&navigate=yes';reboot;'";
        assert!(fire("waze", hostile).is_err());
        assert!(fire("waze", "https://waze.com/ul?x=$(id)").is_err());
        assert!(fire("gmaps", "google.navigation:q=1,2`id`").is_err());
    }

    #[test]
    fn typed_text_rules() {
        // Rejections happen before any container is touched, so these are safe in tests.
        assert!(valid_typed_text("hello world"));
        assert_eq!(typing_script("a b"), "input text 'a%sb'\nexit\n");
        assert_eq!(
            typing_script("';reboot $(x)`"),
            "input text ''\\'';reboot%s$(x)`'\nexit\n"
        );
        assert_eq!(
            typing_script("1%s2"),
            "input text '1%'\ninput text 's2'\nexit\n"
        );
        assert!(type_text("a'; reboot").is_err());
        assert!(type_text("a$(id)").is_err());
        assert!(type_text("").is_err());
    }

    #[test]
    fn location_arguments_are_range_checked_before_any_shell() {
        assert!(location("91", "0", "5").is_err());
        assert!(location("0", "181", "5").is_err());
        assert!(location("30", "-97", "0").is_err());
        assert!(location("nan", "-97", "5").is_err());
        assert!(location("30", "-97", "5000").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_hanging_script_is_killed_with_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let mut sh = Command::new("/bin/sh");
        sh.env("PID_FILE", &pid_file);
        let started = Instant::now();
        let script = "sleep 60 &\necho $! > \"$PID_FILE\"\nwait\n";
        let deadline = Instant::now() + Duration::from_secs(1);
        assert!(run_script(sh, script, deadline).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid = std::fs::read_to_string(pid_file).unwrap();
        // Gone, or a zombie that waits for init.
        thread::sleep(Duration::from_millis(200));
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()));
        assert!(stat.is_err() || stat.unwrap().contains(") Z "));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_that_keeps_the_output_open_does_not_hang_the_helper() {
        let started = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(5);
        let out = run_script(Command::new("/bin/sh"), "sleep 60 &\nexit\n", deadline);
        assert!(out.is_err());
        assert!(started.elapsed() < Duration::from_secs(4));
        let out = run_script(Command::new("/bin/sh"), "echo hi\nexit\n", deadline).unwrap();
        assert_eq!(out.stdout, "hi\n");
    }

    #[test]
    fn arguments_are_bounded() {
        let many = |n: usize| (0..n).map(|_| OsString::from("x"));
        assert_eq!(checked_args(many(MAX_ARGS)).unwrap().len(), MAX_ARGS);
        assert!(checked_args(many(MAX_ARGS + 1)).is_err());
        let long = OsString::from("x".repeat(MAX_ARG_BYTES + 1));
        assert!(checked_args(std::iter::once(long)).is_err());
        #[cfg(windows)]
        let broken = <OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[0xd800]);
        #[cfg(unix)]
        let broken = <OsString as std::os::unix::ffi::OsStringExt>::from_vec(vec![0xff]);
        assert!(checked_args(std::iter::once(broken)).is_err());
    }

    #[test]
    fn only_our_own_app_can_be_made_a_location_source() {
        for bad in ["8.8.8.8", "127.0.0.1", "192.168.240.1;id", "::1", ""] {
            assert!(companion(bad, std::io::empty()).is_err(), "{bad}");
        }
        assert!(
            run(&[
                "companion".into(),
                "com.evil".into(),
                "192.168.240.1".into()
            ])
            .is_err()
        );
        assert_eq!(
            companion_script(Ipv4Addr::new(192, 168, 240, 1), None),
            "appops set org.fordpilink.location android:mock_location allow\n\
             settings put secure location_mode 3\n\
             am start-foreground-service -n org.fordpilink.location/.FeedService \
             --es host 192.168.240.1 --ei port 2947\nexit\n"
        );
        let digits = "0f".repeat(32);
        let token = LinkToken::parse(&digits).unwrap();
        let script = companion_script(Ipv4Addr::new(192, 168, 240, 1), Some(&token));
        assert!(script.ends_with(&format!(
            " --ei port 2947 --es control_token {digits} --ei control_port 2948\nexit\n"
        )));
        let quoted = without_token(&format!("Error: --es control_token {digits}"), &token);
        assert!(!quoted.contains("0f"));
        assert_eq!(without_token("Error: x", &token), "Error: x");
    }

    #[test]
    fn a_token_is_64_hex_digits_or_absent() {
        let digits = "0f".repeat(32);
        let line = format!("{digits}\n");
        let token = token_from(line.as_bytes()).unwrap().unwrap();
        assert_eq!(token.reveal(), digits);
        assert!(token_from(std::io::empty()).unwrap().is_none());
        assert!(token_from(&b"\n"[..]).unwrap().is_none());
        let long = format!("{digits}0");
        let script = "$(id)".repeat(13);
        for bad in [&digits[1..], long.as_str(), script.as_str(), " "] {
            assert!(token_from(bad.as_bytes()).is_err());
        }
        // A wrong one is refused before any container is touched.
        assert!(companion("192.168.240.1", &b"abc"[..]).is_err());
    }

    /// Runs a script against a pretended Android with this package and this
    /// list of services, and prints the list at the end.
    #[cfg(target_os = "linux")]
    fn screen_run(script: &str, package: &str, list: &str) -> String {
        let fakes = format!(
            "list='{list}'\n\
             dumpsys() {{ echo '{package}'; }}\n\
             am() {{ echo started; }}\n\
             settings() {{ if [ $1 = put ]; then [ $3 = accessibility_enabled ] || list=$4; \
             elif [ $1 = delete ]; then list=null; else [ \"$list\" != fail ] && echo \"$list\"; fi; }}\n"
        );
        let script = script.replace("esac\nexit\n", "esac\necho \"$list\"\n");
        let deadline = Instant::now() + Duration::from_secs(5);
        run_script(Command::new("/bin/sh"), &(fakes + &script), deadline)
            .unwrap()
            .stdout
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_our_accessibility_service_is_added() {
        let ours = "org.fordpilink.location/.ScreenService";
        let on = |list: &str| format!("screen=on\n{list}\n");
        let script = screen_script();
        let screen_run = |package: &str, list: &str| screen_run(&script, package, list);
        assert_eq!(screen_run(ours, "null"), on(SCREEN_SERVICE));
        assert_eq!(screen_run(ours, ""), on(SCREEN_SERVICE));
        let both = format!("a.b/.C:{SCREEN_SERVICE}");
        assert_eq!(screen_run(ours, "a.b/.C"), on(&both));
        assert_eq!(screen_run(ours, &both), on(&both));
        assert_eq!(screen_run(ours, ours), on(ours));
        assert_eq!(screen_run("FeedService", "a.b/.C"), "screen=absent\n");
        assert_eq!(screen_run(ours, "fail"), "screen=refused\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_our_accessibility_service_is_taken_out() {
        let ours = "org.fordpilink.location/.ScreenService";
        let script = screen_off_script();
        let run = |list: &str| screen_run(&script, ours, list);
        let off = |list: &str| format!("screen=off\n{list}\n");
        assert_eq!(run(SCREEN_SERVICE), off("null"));
        assert_eq!(run(ours), off("null"));
        assert_eq!(
            run(&format!("a.b/.C:{SCREEN_SERVICE}:d.e/.F")),
            off("a.b/.C:d.e/.F")
        );
        assert_eq!(run(&format!("{SCREEN_SERVICE}:a.b/.C")), off("a.b/.C"));
        // Nothing of ours: nothing is written.
        for list in ["null", "", "a.b/.C", "a.b/.ScreenService"] {
            assert_eq!(run(list), off(list));
        }
        assert_eq!(run("fail"), "screen=refused\n");
        let old = screen_run(&script, "FeedService", "a.b/.C");
        assert_eq!(old, "screen=absent\n");
    }

    /// Runs the script against a pretended Android: this package, this list of
    /// listeners, and a `cmd` that does this. Prints the commands it got too.
    #[cfg(target_os = "linux")]
    fn turns_run(on: bool, package: &str, list: &str, cmd: &str) -> String {
        let fakes = format!(
            "list='{list}'\n\
             dumpsys() {{ echo '{package}'; }}\n\
             sleep() {{ :; }}\n\
             cmd() {{ echo \"$*\" >&3; {cmd}; }}\n\
             settings() {{ [ \"$list\" != fail ] && echo \"$list\"; }}\n\
             exec 3>&1\n"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        run_script(
            Command::new("/bin/sh"),
            &(fakes + &turns_script(on)),
            deadline,
        )
        .unwrap()
        .stdout
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_our_listener_is_given_and_loses_the_right() {
        let ours = "org.fordpilink.location/.TurnListener";
        let both = format!("a.b/.C:{TURN_LISTENER}");
        let allow = format!("notification allow_listener {TURN_LISTENER}\n");
        let take = format!("notification disallow_listener {TURN_LISTENER}\n");
        let run = |on, list: &str, cmd: &str| turns_run(on, ours, list, cmd);
        // A right that is there is not given again.
        assert_eq!(run(true, &both, ":"), "turns=on\n");
        assert_eq!(run(true, ours, ":"), "turns=on\n");
        for list in ["null", "", "a.b/.C", "a.b/.TurnListener"] {
            assert_eq!(run(false, list, ":"), take.clone() + "turns=off\n");
        }
        let given = format!("list='{both}'");
        assert_eq!(run(true, "a.b/.C", &given), allow.clone() + "turns=on\n");
        assert_eq!(run(false, &both, "list=null"), take.clone() + "turns=off\n");
        assert_eq!(run(true, "null", ":"), allow.clone() + "turns=refused\n");
        assert_eq!(run(false, &both, ":"), take + "turns=refused\n");
        assert_eq!(run(true, "fail", ":"), allow + "turns=refused\n");
        assert_eq!(
            turns_run(true, "FeedService", "null", ":"),
            "turns=absent\n"
        );
    }

    #[test]
    fn the_right_to_read_turns_is_for_our_service_only() {
        for on in [true, false] {
            let script = turns_script(on);
            assert_eq!(script.matches("cmd notification").count(), 1);
            let word = if on {
                " allow_listener "
            } else {
                " disallow_listener "
            };
            assert!(script.contains(&format!("{word}{TURN_LISTENER} ")));
            assert!(!script.contains("settings put"));
        }
        assert!(run(&["turns".into(), "maybe".into()]).is_err());
        for good in ["turns=on\n", "turns=off\n", "turns=absent\n"] {
            assert_eq!(turns_answer(good), good);
        }
        for bad in ["", "Error: no such command", "turns=on\nx"] {
            assert_eq!(turns_answer(bad), "turns=refused\n");
        }
    }

    #[test]
    fn the_answer_about_the_screen_service_is_a_known_one() {
        assert_eq!(screen_answer("screen=off\n"), "screen=off\n");
        assert_eq!(screen_answer("screen=on\n"), "screen=on\n");
        assert_eq!(screen_answer("screen=absent\n"), "screen=absent\n");
        assert_eq!(screen_answer("cmd: what"), "screen=refused\n");
        assert_eq!(screen_answer(""), "screen=refused\n");
    }

    #[test]
    fn a_missing_location_app_is_told_from_an_android_that_starts() {
        let there = "package:/data/app/x/base.apk\nasked=0\n";
        assert_eq!(companion_answer(there, ""), Some("yes\n"));
        assert_eq!(companion_answer("asked=1\n", ""), Some("no\n"));
        let starting = "cmd: Can't find service: package";
        assert_eq!(companion_answer("asked=20\n", starting), None);
        assert_eq!(companion_answer("asked=1\n", starting), None);
        assert_eq!(companion_answer("", ""), None);
    }

    #[test]
    fn location_replies_are_classified_on_both_streams() {
        // Accepted: Android prints nothing for a test-provider location.
        assert!(!location_refused("", ""));
        assert!(!location_refused("\n", "  "));
        // `cmd location` writes its errors to stderr while the shell exits 0.
        assert!(location_refused(
            "",
            "Error: provider gps is not a test provider"
        ));
        assert!(location_refused(
            "",
            "java.lang.IllegalArgumentException: no such provider"
        ));
        assert!(location_refused("", "Unknown command: providers"));
        assert!(location_refused("usage: cmd location [subcommand]", ""));
        assert!(location_refused("Usage: cmd location", ""));
        assert!(location_refused("ERROR: x", ""));
        assert!(location_refused(
            "",
            "cmd: Failure calling service: unknown COMMAND"
        ));
    }

    #[test]
    fn reply_detail_prefers_stderr_and_is_bounded() {
        assert_eq!(reply_detail("out", "  bad syntax\n"), "bad syntax");
        assert_eq!(reply_detail("usage: x\ty", ""), "usage: x y");
        assert_eq!(reply_detail("", &"e".repeat(900)).chars().count(), 200);
    }

    #[test]
    fn setup_lines_are_sent_only_without_a_provider() {
        let first = location_script(30.5, -97.25, 5.0, true);
        assert!(first.starts_with(LOCATION_ADD));
        assert!(first.contains(LOCATION_ENABLE));
        let later = location_script(30.5, -97.25, 5.0, false);
        assert_eq!(
            later,
            "cmd location providers set-test-provider-location gps --location 30.500000,-97.250000 --accuracy 5.0\nexit\n"
        );
    }

    #[test]
    fn marker_is_created_exclusively_and_never_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("location-provider");
        assert!(!marker_present(&marker));
        write_marker(&marker).unwrap();
        assert!(marker_present(&marker));
        // A second write keeps the file and is not an error.
        write_marker(&marker).unwrap();
        // A directory in the marker's place is not a marker.
        let odd = dir.path().join("odd");
        std::fs::create_dir(&odd).unwrap();
        assert!(!marker_present(&odd));
    }

    #[test]
    fn marker_directory_is_outside_the_daemon_runtime_dir() {
        assert!(!Path::new(MARKER_DIR).starts_with("/run/carlink/"));
        assert_ne!(MARKER_DIR, "/run/carlink");
    }

    /// Android with one app, and a clock that only its calls move.
    struct Phone {
        base: Instant,
        clock: Duration,
        /// It has a process and a screen.
        running: bool,
        /// How long after its start it is in front; `None` never.
        slow: Option<Duration>,
        front_at: Option<Duration>,
        /// What a link gets for an answer; `None` none at all.
        link: Option<&'static str>,
        /// The daemon gives up after this long.
        given_up: Duration,
        /// "main" and "link", with the second each was sent.
        sent: Vec<(&'static str, u64)>,
    }

    impl Phone {
        fn new(running: bool, slow: Option<u64>) -> Self {
            Self {
                base: Instant::now(),
                clock: Duration::ZERO,
                running,
                slow: slow.map(Duration::from_secs),
                front_at: None,
                link: Some("Starting: Intent { dat=https://waze.com/... pkg=com.waze }\n"),
                given_up: Duration::MAX,
                sent: Vec::new(),
            }
        }

        fn fire(&mut self) -> Result<String> {
            let answer = fire_in(self, "com.waze", "https://waze.com/ul?ll=1%2C2");
            assert!(self.clock <= FIRE_BUDGET + POLL, "{:?}", self.clock);
            answer
        }

        fn sends(&mut self, what: &'static str) {
            self.sent.push((what, self.clock.as_secs()));
            if self.front_at.is_none() {
                self.front_at = self.slow.map(|s| self.clock + s);
            }
        }

        fn count(&self, what: &str) -> usize {
            self.sent.iter().filter(|(w, _)| *w == what).count()
        }
    }

    impl Android for Phone {
        fn shell(&mut self, script: &str, deadline: Instant) -> Result<ShellOutput> {
            assert!(self.now() < deadline, "no time left");
            let limit = deadline - self.base;
            self.clock += Duration::from_millis(300);
            let mut stdout = String::new();
            if script.contains("action.MAIN") {
                self.sends("main");
                stdout.push_str("Starting: Intent { act=android.intent.action.MAIN }\n");
            } else if script.contains("action.VIEW") {
                self.sends("link");
                let Some(answer) = self.link else {
                    self.clock = limit.min(self.clock + SHELL_DEADLINE);
                    bail!(NoAnswer);
                };
                stdout.push_str(answer);
            } else if script.contains("echo running") {
                stdout.push_str("pid=812\n");
                if self.running {
                    stdout.push_str("running\n");
                }
            }
            if script.contains("echo resumed") {
                let looked = self.clock;
                self.clock = limit.min(looked + POLL * LOOKS);
                if let Some(at) = self.front_at.filter(|at| *at <= self.clock) {
                    self.clock = at.max(looked);
                    stdout.push_str("resumed\n");
                }
            }
            Ok(ShellOutput {
                stdout,
                stderr: String::new(),
            })
        }

        fn now(&self) -> Instant {
            self.base + self.clock
        }

        fn pause(&mut self, time: Duration) {
            self.clock += time;
        }

        fn wanted(&self) -> bool {
            self.clock < self.given_up
        }
    }

    #[test]
    fn an_app_that_runs_gets_the_link_at_once() {
        let mut phone = Phone::new(true, Some(0));
        assert_eq!(phone.fire().unwrap(), "opened\npid=812\n");
        assert_eq!(phone.sent, [("link", 0)]);
        assert!(phone.clock < Duration::from_secs(1));
    }

    #[test]
    fn an_app_that_starts_gets_the_link_once_when_it_is_there() {
        let mut phone = Phone::new(false, Some(11));
        assert!(phone.fire().unwrap().starts_with("opened\n"));
        assert_eq!(phone.sent.len(), 2);
        assert_eq!(phone.sent[0].0, "main");
        assert!(phone.sent[1].0 == "link" && phone.sent[1].1 >= 11);

        // Later than the link can wait, but in time to be seen.
        let mut phone = Phone::new(false, Some(20));
        assert!(phone.fire().unwrap().starts_with("opened\n"));
        assert_eq!(phone.count("link"), 1);

        // Never seen in front: that is no failure, and no second link.
        for running in [true, false] {
            let mut phone = Phone::new(running, None);
            assert!(phone.fire().unwrap().starts_with("opening\n"));
            assert_eq!(phone.count("link"), 1);
        }
    }

    #[test]
    fn a_link_that_is_refused_or_not_answered_is_not_sent_again() {
        let mut phone = Phone::new(true, Some(0));
        phone.link = Some(
            "Starting: Intent { }\n\
             Error: Activity not started, unable to resolve Intent { dat=waze://?q=home }\n",
        );
        let error = phone.fire().unwrap_err().to_string();
        assert!(error.contains("unable to resolve") && !error.contains("home"));
        assert_eq!(phone.count("link"), 1);
        phone.sent.clear();
        phone.link = None;
        assert!(phone.fire().unwrap().starts_with("opening\n"));
        assert_eq!(phone.count("link"), 1);
    }

    #[test]
    fn a_link_nobody_waits_for_any_more_is_not_sent() {
        let mut phone = Phone::new(false, Some(6));
        phone.given_up = Duration::from_secs(5);
        assert!(phone.fire().is_err());
        assert_eq!(phone.count("link"), 0);
    }

    #[test]
    fn the_link_script_opens_the_one_window_and_keeps_the_screen_of_the_app() {
        let script = link_script("com.waze", "waze://?ll=1,2");
        assert!(script.starts_with(ONE_WINDOW));
        let start = "\nam start -a android.intent.action.VIEW -d 'waze://?ll=1,2' \
                     -p com.waze -f 0x34000000\n";
        assert!(script.contains(start) && !script.contains(" -W"));
        assert!(!start_refused(
            "Starting: Intent { dat=geo:0,0?q=Error }",
            ""
        ));
        assert!(start_refused("", "") && start_refused("Starting: x", "Exception"));
    }

    #[test]
    fn the_end_of_a_process_is_told_without_other_text() {
        let seen = "pid=\nexit: timestamp=2026-01-02 10:11:12.345 pid=700 realUid=1\n\
                    exit: process=com.waze reason=3 (LOW MEMORY) subreason=0 (UNKNOWN) \
                    status=0 description=secret\n";
        assert_eq!(
            process_note(seen),
            "pid=\nended=2026-01-02 10:11:12.345 pid=700 \
             reason=3 (LOW MEMORY) subreason=0 (UNKNOWN)\n"
        );
        assert_eq!(process_note("pid=12 13\n"), "pid=12\n");
        assert_eq!(process_note("Starting: Intent"), "");
        assert!(process_lines("com.spotify.music").is_empty());
    }

    /// The scripts against a pretended Android.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_scripts_find_a_running_app_and_the_one_in_front() {
        let run = |front: &str, pid: &str, script: &str| {
            let fakes = format!(
                "dumpsys() {{ if [ $2 = exit-info ]; then\n\
                 echo '   timestamp=2026-01-02 10:11:12 pid=7 realUid=1'\n\
                 echo '   process=com.waze reason=4 (CRASH) subreason=0 (UNKNOWN) status=0'\n\
                 else echo ' * Hist  #0: ActivityRecord{{1 u0 com.waze/.Main t5}}'\n\
                 echo ' topResumedActivity=ActivityRecord{{1 u0 {front}/.Main t5}}'; fi; }}\n\
                 pidof() {{ echo '{pid}'; }}\n\
                 sleep() {{ :; }}\n"
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            let script = fakes + script;
            run_script(Command::new("/bin/sh"), &script, deadline)
                .unwrap()
                .stdout
        };
        let state = state_script("com.waze");
        let seen = run("com.waze", "812", &state);
        assert!(seen.ends_with("\nrunning\n"), "{seen}");
        assert_eq!(
            process_note(&seen),
            "pid=812\nended=2026-01-02 10:11:12 pid=7 reason=4 (CRASH) subreason=0 (UNKNOWN)\n"
        );
        assert!(!run("com.waze", "", &state).contains("running"));
        let wait = format!("{}exit\n", wait_lines("com.waze"));
        assert_eq!(run("com.waze", "812", &wait), "resumed\n");
        assert_eq!(run("com.waze.other", "812", &wait), "");
    }

    #[test]
    fn only_two_apps_may_go_on_behind_another() {
        let script = keep_script();
        assert!(script.contains("for p in com.waze com.spotify.music; do\n"));
        for part in [
            "cmd deviceidle whitelist +$p",
            "RUN_ANY_IN_BACKGROUND allow",
            "am set-standby-bucket $p active",
        ] {
            assert!(script.contains(part), "{part}");
        }
        assert!(run(&["keep".into(), "org.example.other".into()]).is_err());
    }

    #[test]
    fn keys_are_mapped_to_keycodes() {
        assert!(key("drop table").is_err());
    }
}
