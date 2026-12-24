//! The real program with a configuration file that a power cut or a typo broke.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use carlink_core::ipc::{IPC_VERSION, decode_line, encode_line};
use carlink_core::{ShellCommand, ShellEvent};

/// Kills the daemon when a test fails half-way.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_damaged_file_starts_the_daemon_and_is_told_on_the_screen() {
    let dir = tempfile::tempdir().unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = dir.path().join("carlink.toml");
    std::fs::write(
        &config,
        format!(
            "[shell]\nipc_addr = \"127.0.0.1:{port}\"\nspawn = false\n\
             [http]\nenabled = false\nport = \"no number\"\n\
             [phone]\nenabled = false\n\
             [apps.waydroid]\nenabled = false\n\
             [carplay.video\nmax_f"
        ),
    )
    .unwrap();

    let check = Command::new(env!("CARGO_BIN_EXE_carlinkd"))
        .args(["--check-config", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    assert!(!check.status.success(), "the check stays strict");

    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_carlinkd"))
            .args(["--simulate", "--config"])
            .arg(&config)
            .env("TMP", dir.path())
            .env("TEMP", dir.path())
            .env("TMPDIR", dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut stream = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(stream) => break stream,
            Err(e) => assert!(Instant::now() < deadline, "no daemon: {e}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let hello = ShellCommand::Hello {
        version: IPC_VERSION,
    };
    stream
        .write_all(encode_line(&hello).unwrap().as_bytes())
        .unwrap();
    let told = BufReader::new(stream)
        .lines()
        .map_while(Result::ok)
        .take_while(|_| Instant::now() < deadline)
        .filter_map(|line| {
            decode_line::<ShellEvent>(&format!("{line}\n"))
                .ok()
                .flatten()
        })
        .any(|event| matches!(event, ShellEvent::Toast { text, .. } if text.contains("damaged")));
    assert!(told);
}
