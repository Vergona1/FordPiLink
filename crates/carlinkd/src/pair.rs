//! `carlinkd --pair-phone`: pairs a phone from a terminal, for a Pi without a
//! screen. It talks to the running daemon like the car screen does.

use std::io::{BufRead, Write};
use std::time::Duration;

use anyhow::{Context, bail};
use carlink_core::ipc::{
    IPC_VERSION, LineBuffer, PairingCommand, PairingState, decode_line, encode_line,
};
use carlink_core::{ShellCommand, ShellEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// How long the daemon may take to open the pairing window.
const OPEN_WAIT: Duration = Duration::from_secs(20);

/// What to do after a pairing state from the daemon.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait,
    /// The window is open now.
    Opened,
    /// Compare this code with the phone.
    Ask {
        name: String,
        code: String,
    },
    /// A phone was added.
    Paired(String),
    /// The window closed without a new phone.
    Closed,
}

/// Follows the pairing states of one run.
#[derive(Debug, Default)]
struct Progress {
    known: Option<Vec<String>>,
    open: bool,
    asked: Option<String>,
}

impl Progress {
    fn next(&mut self, state: &PairingState) -> Step {
        let Some(known) = &self.known else {
            self.known = Some(
                state
                    .bluetooth_devices
                    .iter()
                    .map(|(address, _)| address.clone())
                    .collect(),
            );
            return self.window(state);
        };
        if let Some((_, name)) = state
            .bluetooth_devices
            .iter()
            .find(|(address, _)| !known.contains(address))
        {
            return Step::Paired(plain(name));
        }
        self.window(state)
    }

    fn window(&mut self, state: &PairingState) -> Step {
        if let Some(code) = &state.bluetooth_passkey {
            if self.asked.as_ref() == Some(code) {
                return Step::Wait;
            }
            self.asked = Some(code.clone());
            return Step::Ask {
                name: plain(state.bluetooth_candidate.as_deref().unwrap_or("a phone")),
                code: plain(code),
            };
        }
        self.asked = None;
        match (self.open, state.bluetooth_discoverable) {
            (false, true) => {
                self.open = true;
                Step::Opened
            }
            (true, false) => Step::Closed,
            _ => Step::Wait,
        }
    }
}

/// A phone chooses its own name: nothing in it may steer the terminal.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(60).collect()
}

/// Runs one pairing against the daemon at `addr`.
#[allow(clippy::print_stdout)]
pub async fn run(addr: &str) -> anyhow::Result<()> {
    let mut stream = TcpStream::connect(addr)
        .await
        .context("the FordPiLink daemon is not running")?;
    send(
        &mut stream,
        &ShellCommand::Hello {
            version: IPC_VERSION,
        },
    )
    .await?;
    send(
        &mut stream,
        &ShellCommand::Pairing(PairingCommand::StartBluetoothPairing),
    )
    .await?;

    let mut progress = Progress::default();
    let mut lines = LineBuffer::new();
    let mut buf = vec![0_u8; 16 * 1024];
    loop {
        while let Some(line) = lines.next_line()? {
            let state = match decode_line::<ShellEvent>(&line)? {
                Some(ShellEvent::Pairing(state)) => state,
                Some(ShellEvent::Hello { version }) if version != IPC_VERSION => {
                    bail!("the running daemon is another version; restart it")
                }
                _ => continue,
            };
            match progress.next(&state) {
                Step::Wait => {}
                Step::Opened => println!(
                    "Ready. On the phone open Settings, Bluetooth, and tap this Pi's name."
                ),
                Step::Ask { name, code } => {
                    print!("{name} shows a code. Is it {code}? [y/n] ");
                    std::io::stdout().flush()?;
                    let accept = tokio::task::spawn_blocking(answer).await??;
                    send(
                        &mut stream,
                        &ShellCommand::Pairing(PairingCommand::ConfirmBluetoothPasskey { accept }),
                    )
                    .await?;
                    println!(
                        "{}",
                        if accept {
                            "Now tap Pair on the phone."
                        } else {
                            "Refused."
                        }
                    );
                }
                Step::Paired(name) => {
                    println!("Paired with {name}. It connects by itself from now on.");
                    return Ok(());
                }
                Step::Closed => bail!("no phone was paired in time; run the command again"),
            }
        }
        let read = stream.read(&mut buf);
        let n = if progress.open {
            read.await?
        } else {
            tokio::time::timeout(OPEN_WAIT, read)
                .await
                .context("Bluetooth did not answer; see: journalctl -u carlinkd")??
        };
        if n == 0 {
            bail!("the daemon closed the connection");
        }
        lines.push(&buf[..n]);
    }
}

fn answer() -> std::io::Result<bool> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

async fn send(stream: &mut TcpStream, command: &ShellCommand) -> anyhow::Result<()> {
    stream.write_all(encode_line(command)?.as_bytes()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(open: bool, code: Option<&str>, phones: &[&str]) -> PairingState {
        PairingState {
            bluetooth_discoverable: open,
            bluetooth_passkey: code.map(Into::into),
            bluetooth_candidate: code.map(|_| "My\u{1b}[2J phone".into()),
            bluetooth_devices: phones
                .iter()
                .map(|a| ((*a).to_owned(), format!("phone {a}")))
                .collect(),
            ..PairingState::default()
        }
    }

    #[test]
    fn a_pairing_runs_from_open_to_paired() {
        let mut p = Progress::default();
        assert_eq!(p.next(&state(false, None, &["A"])), Step::Wait);
        assert_eq!(p.next(&state(true, None, &["A"])), Step::Opened);
        let ask = Step::Ask {
            name: "My[2J phone".into(),
            code: "123456".into(),
        };
        assert_eq!(p.next(&state(true, Some("123456"), &["A"])), ask);
        // The same state again does not ask twice.
        assert_eq!(p.next(&state(true, Some("123456"), &["A"])), Step::Wait);
        assert_eq!(
            p.next(&state(false, None, &["A", "B"])),
            Step::Paired("phone B".into())
        );
    }

    #[test]
    fn a_window_that_closes_without_a_phone_ends_the_run() {
        let mut p = Progress::default();
        assert_eq!(p.next(&state(true, None, &[])), Step::Opened);
        assert_eq!(p.next(&state(false, None, &[])), Step::Closed);
    }
}
