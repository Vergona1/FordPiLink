//! The real program against the made-up car, with a shell connected.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use carlink_core::ipc::{IPC_VERSION, MusicCommand, SpotifyCommand, decode_line, encode_line};
use carlink_core::{AppId, LinkPhase, ShellCommand, ShellEvent};

/// Kills the daemon when a test fails half-way.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Shell {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl Shell {
    fn connect(port: u16) -> Self {
        let deadline = Instant::now() + Duration::from_secs(20);
        let stream = loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(stream) => break stream,
                Err(e) => assert!(Instant::now() < deadline, "no daemon: {e}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
        }
    }

    fn send(&mut self, command: &ShellCommand) {
        self.writer
            .write_all(encode_line(command).unwrap().as_bytes())
            .unwrap();
    }

    /// Reads until `want` matches and returns everything read.
    fn until(&mut self, what: &str, want: impl Fn(&ShellEvent) -> bool) -> Vec<ShellEvent> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut seen = Vec::new();
        loop {
            let mut line = String::new();
            let n = self.reader.read_line(&mut line).unwrap_or(0);
            assert!(
                n > 0 && Instant::now() < deadline,
                "no {what}; got {seen:?}"
            );
            if let Some(event) = decode_line::<ShellEvent>(&line).unwrap() {
                let done = want(&event);
                seen.push(event);
                if done {
                    return seen;
                }
            }
        }
    }
}

#[test]
fn a_simulated_drive_streams_and_answers_the_shell() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let state = dir.path().join("state");
    let config = dir.path().join("carlink.toml");
    let slashes = |p: &std::path::Path| p.to_string_lossy().replace('\\', "/");
    std::fs::write(
        &config,
        format!(
            "[general]\ndata_dir = \"{}\"\n\
             [shell]\nipc_addr = \"127.0.0.1:{port}\"\nspawn = false\n\
             [http]\nenabled = false\n\
             [phone]\nenabled = false\n\
             [apps.waydroid]\nenabled = false\n",
            slashes(&state)
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_carlinkd"))
        .args(["--simulate-for", "12", "--config"])
        .arg(&config)
        // The simulated state goes below the temporary directory.
        .env("TMP", dir.path())
        .env("TEMP", dir.path())
        .env("TMPDIR", dir.path())
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut daemon = Daemon(child);
    let log = daemon.0.stderr.take().unwrap();
    let log = std::thread::spawn(move || {
        BufReader::new(log)
            .lines()
            .map_while(Result::ok)
            .collect::<Vec<_>>()
            .join("\n")
    });

    // A web page that reaches the port gets nothing.
    let mut page = Shell::connect(port);
    page.writer
        .write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    assert_eq!(page.reader.read_line(&mut answer).unwrap_or(0), 0);

    let mut shell = Shell::connect(port);
    shell.send(&ShellCommand::Hello {
        version: IPC_VERSION,
    });
    let first = shell.until("replay", |e| matches!(e, ShellEvent::Pairing(_)));
    assert_eq!(
        first[0],
        ShellEvent::Hello {
            version: IPC_VERSION
        }
    );
    assert!(first.contains(&ShellEvent::Foreground { app: AppId::Home }));
    assert!(first.iter().any(|e| matches!(e, ShellEvent::Spotify(_))));

    // Commands: answered, refused or failed, but never left open.
    shell.send(&ShellCommand::Ping);
    shell.until("pong", |e| *e == ShellEvent::Pong);
    shell.send(&ShellCommand::Spotify(SpotifyCommand::GetStatus));
    shell.until("Spotify status", |e| matches!(e, ShellEvent::Spotify(_)));
    shell.send(&ShellCommand::Music(MusicCommand::Next));
    shell.until(
        "failed music command",
        |e| matches!(e, ShellEvent::CommandFailed { command, .. } if command == "music.next"),
    );
    shell.send(&ShellCommand::TypeText {
        text: "typed-secret".into(),
    });
    shell.until(
        "refused typing",
        |e| matches!(e, ShellEvent::CommandFailed { command, .. } if command == "type_text"),
    );
    shell.send(&ShellCommand::SetSetting {
        key: "general.units".into(),
        value: serde_json::json!("metric"),
    });
    shell.until(
        "new units",
        |e| matches!(e, ShellEvent::Settings(s) if !s.imperial_units),
    );

    // A second shell gets the state that was built up, the drive included.
    let mut late = Shell::connect(port);
    late.send(&ShellCommand::Hello {
        version: IPC_VERSION,
    });
    late.until(
        "streaming",
        |e| matches!(e, ShellEvent::Link(l) if l.phase == LinkPhase::Streaming),
    );
    late.until(
        "a position from the car",
        |e| matches!(e, ShellEvent::Vehicle { state, .. } if state.position.is_some()),
    );

    let status = daemon.0.wait().unwrap();
    let log = log.join().unwrap();
    assert!(status.success(), "{status}\n{log}");
    assert!(!log.contains("typed-secret"), "typed text in the log");
    assert!(!state.exists(), "the simulation wrote to the real state");
}

/// Runs a car with a wide screen and gives the shell once the picture is on its way.
fn wide_drive(dir: &std::path::Path, view_areas: bool) -> (Daemon, Shell, Vec<ShellEvent>) {
    let port = free_port();
    let config = dir.join("carlink.toml");
    let state = dir.join("state").to_string_lossy().replace('\\', "/");
    std::fs::write(
        &config,
        format!(
            "[general]\ndata_dir = \"{state}\"\n\
             [carplay]\nview_areas = {view_areas}\n\
             [shell]\nipc_addr = \"127.0.0.1:{port}\"\nspawn = false\n\
             [http]\nenabled = false\n\
             [phone]\nenabled = false\n\
             [apps.waydroid]\nenabled = false\n"
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_carlinkd"))
        .args(["--simulate-for", "12", "--simulate-size", "1920x882"])
        .arg("--config")
        .arg(&config)
        .env("TMP", dir)
        .env("TEMP", dir)
        .env("TMPDIR", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let daemon = Daemon(child);
    let mut shell = Shell::connect(port);
    shell.send(&ShellCommand::Hello {
        version: IPC_VERSION,
    });
    let seen = shell.until(
        "streaming",
        |e| matches!(e, ShellEvent::Link(l) if l.phase == LinkPhase::Streaming),
    );
    (daemon, shell, seen)
}

#[test]
fn the_shell_gets_the_other_size_of_the_picture_and_back() {
    let dir = tempfile::tempdir().unwrap();
    let (mut daemon, mut shell, seen) = wide_drive(dir.path(), true);
    let size = |event: &ShellEvent, width: u32| {
        matches!(event, ShellEvent::Display { display }
            if display.width_px == width && display.other_area.is_some())
    };
    if !seen.iter().any(|e| size(e, 1334)) {
        shell.until("the small picture", |e| size(e, 1334));
    }
    shell.send(&ShellCommand::SwitchScreenSize);
    shell.until("the large picture", |e| size(e, 1920));
    shell.send(&ShellCommand::SwitchScreenSize);
    shell.until("the small picture again", |e| size(e, 1334));
    // Success says that the car found nothing wrong either.
    assert!(daemon.0.wait().unwrap().success());
}

#[test]
fn without_view_areas_the_picture_has_one_size() {
    let dir = tempfile::tempdir().unwrap();
    let (mut daemon, mut shell, seen) = wide_drive(dir.path(), false);
    let whole = |event: &ShellEvent| {
        matches!(event, ShellEvent::Display { display }
            if display.width_px == 1920 && display.other_area.is_none())
    };
    if !seen.iter().any(whole) {
        shell.until("the whole picture", whole);
    }
    shell.send(&ShellCommand::SwitchScreenSize);
    shell.until(
        "refused switch",
        |e| matches!(e, ShellEvent::CommandFailed { command, .. } if command == "switch_screen_size"),
    );
    assert!(daemon.0.wait().unwrap().success());
}

#[test]
fn a_taken_shell_address_is_found_before_the_phone_appears_on_the_bus() {
    let dir = tempfile::tempdir().unwrap();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let config = dir.path().join("carlink.toml");
    let state = dir.path().to_string_lossy().replace('\\', "/");
    std::fs::write(
        &config,
        format!(
            "[general]\ndata_dir = \"{state}\"\n\
             [shell]\nipc_addr = \"127.0.0.1:{port}\"\nspawn = false\n\
             [http]\nenabled = false\n\
             [phone]\nenabled = false\n\
             [apps.waydroid]\nenabled = false\n"
        ),
    )
    .unwrap();
    let ended = Command::new(env!("CARGO_BIN_EXE_carlinkd"))
        .args(["--simulate", "--config"])
        .arg(&config)
        .env("TMP", dir.path())
        .env("TEMP", dir.path())
        .env("TMPDIR", dir.path())
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&ended.stderr);
    assert!(!ended.status.success());
    assert!(log.contains("listening on"), "{log}");
    // The other services start after the USB side.
    assert!(!log.contains("phone subsystem starting"), "{log}");
}

#[test]
fn the_configuration_can_be_printed_and_checked() {
    let run = |args: &[&std::ffi::OsStr]| {
        Command::new(env!("CARGO_BIN_EXE_carlinkd"))
            .args(args)
            .output()
            .unwrap()
    };
    let printed = run(&["--print-default-config".as_ref()]);
    assert!(printed.status.success());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.toml");
    std::fs::write(&path, &printed.stdout).unwrap();
    let check = |path: &std::path::Path| {
        run(&[
            "--check-config".as_ref(),
            "--config".as_ref(),
            path.as_os_str(),
        ])
    };
    assert!(check(&path).status.success());

    std::fs::write(&path, "[shell]\nspwan = true\n").unwrap();
    let typo = check(&path);
    assert!(typo.status.success());
    assert!(String::from_utf8_lossy(&typo.stdout).contains("shell.spwan"));

    std::fs::write(&path, "[usb]\nrole_switch_grace_ms = 1\n").unwrap();
    assert!(!check(&path).status.success());
    assert!(!check(&dir.path().join("missing.toml")).status.success());
}
