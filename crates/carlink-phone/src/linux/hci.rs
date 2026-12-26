//! Listens to the kernel's Bluetooth monitor during a call, for the log ([`crate::air`]).
//!
//! It only listens, and only while a call is on. The daemon may because of
//! `cap_net_raw`; without that the call goes on and the log has less to say. A filter in
//! the kernel lets through the commands and events of the radio and the first bytes of
//! each sound packet. Contacts, music and voice do not get here.

#![allow(unsafe_code)]

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

use carlink_core::Shutdown;
use carlink_core::task::keep_running;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval};

use super::HfpLink;
use crate::air::{Air, AirNews, reason_text};

/// How long is still listened after a call: the links end a moment later than it.
const AFTER_CALL: Duration = Duration::from_secs(5);
/// Bytes of a packet that are read. The longest event needed has 25.
const PACKET: usize = 64;

const BTPROTO_HCI: libc::c_int = 1;
const HCI_DEV_NONE: u16 = 0xFFFF;
const HCI_CHANNEL_MONITOR: u16 = 2;

/// `struct sockaddr_hci`.
#[repr(C)]
struct SockaddrHci {
    family: libc::sa_family_t,
    dev: u16,
    channel: u16,
}

/// Which packets the kernel hands over, and how much of each. The kind stands in the
/// first two bytes, low one first; the filter reads the high one first.
fn filter() -> [libc::sock_filter; 8] {
    let step = |code, jt, k| libc::sock_filter { code, jt, jf: 0, k };
    let (load, equal, take) = (0x28, 0x15, 0x06);
    [
        step(load, 0, 0),
        step(equal, 4, 0x0200),
        step(equal, 3, 0x0300),
        step(equal, 3, 0x0600),
        step(equal, 2, 0x0700),
        step(take, 0, 0),
        // Commands and events.
        step(take, 0, PACKET as u32),
        // Sound: the header, the handle and the length.
        step(take, 0, 9),
    ]
}

fn open_monitor() -> io::Result<AsyncFd<OwnedFd>> {
    let kind = libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    // SAFETY: no pointers are passed.
    let raw = unsafe { libc::socket(libc::AF_BLUETOOTH, kind, BTPROTO_HCI) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a socket just made here, and nothing else owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut steps = filter();
    let program = libc::sock_fprog {
        len: steps.len() as libc::c_ushort,
        filter: steps.as_mut_ptr(),
    };
    // Before the bind, so that nothing comes in without it.
    // SAFETY: `program` and the steps it points to live through the call, which copies
    // them, and the length is that of `sock_fprog`.
    let done = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            (&raw const program).cast(),
            size_of::<libc::sock_fprog>() as libc::socklen_t,
        )
    };
    if done != 0 {
        return Err(io::Error::last_os_error());
    }
    let address = SockaddrHci {
        family: libc::AF_BLUETOOTH as libc::sa_family_t,
        dev: HCI_DEV_NONE,
        channel: HCI_CHANNEL_MONITOR,
    };
    // SAFETY: `address` has the layout of `sockaddr_hci` and its length is given.
    let done = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&raw const address).cast(),
            size_of::<SockaddrHci>() as libc::socklen_t,
        )
    };
    if done != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the `OwnedFd` keeps the socket open for as long as the `AsyncFd` has it.
    Ok(unsafe { AsyncFd::register(fd) }?)
}

/// The next packet, cut to the length of `buf`.
async fn next_packet(fd: &AsyncFd<OwnedFd>, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let mut ready = fd.readable().await?;
        let read = ready.try_io(|fd| {
            // SAFETY: `buf` is valid for writes of its length.
            let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            usize::try_from(n).map_err(|_| io::Error::last_os_error())
        });
        if let Ok(read) = read {
            return read;
        }
    }
}

fn say(news: AirNews) {
    let of = |audio| if audio { "call audio" } else { "Bluetooth" };
    match news {
        AirNews::PhoneOpens => tracing::info!("radio: the phone opens call audio"),
        AirNews::PiOpens => tracing::info!("radio: the Pi opens call audio"),
        AirNews::PiRefuses { reason } => {
            tracing::info!(reason, "radio: the Pi refuses call audio");
        }
        AirNews::Opened {
            status,
            transparent,
        } => tracing::info!(
            status,
            why = reason_text(status),
            transparent,
            "radio: call audio opened, if the status is 0"
        ),
        AirNews::PiEnds { audio, reason } => {
            tracing::info!(link = of(audio), reason, "radio: the Pi ends a link");
        }
        AirNews::Closed { audio, reason } => tracing::info!(
            link = of(audio),
            reason,
            why = reason_text(reason),
            "radio: a link ended"
        ),
    }
}

/// Waits until a call is on, or is over. `false` when the phone service is gone.
async fn call_is(link: &mut watch::Receiver<HfpLink>, on: bool) -> bool {
    link.wait_for(|link| link.in_call == on).await.is_ok()
}

async fn listen(fd: &AsyncFd<OwnedFd>, link: &mut watch::Receiver<HfpLink>) -> io::Result<()> {
    let mut air = Air::default();
    let mut second = interval(Duration::from_secs(1));
    second.set_missed_tick_behavior(MissedTickBehavior::Skip);
    second.tick().await;
    let mut buf = [0; PACKET];
    let mut over: Option<Instant> = None;
    loop {
        tokio::select! {
            read = next_packet(fd, &mut buf) => {
                if let Some(news) = air.packet(buf.get(..read?).unwrap_or_default()) {
                    say(news);
                }
            }
            _ = second.tick() => {
                for sound in air.second() {
                    tracing::info!(
                        seconds = sound.seconds,
                        received = sound.received,
                        damaged = sound.damaged,
                        sent = sound.sent,
                        "radio: sound packets of the call"
                    );
                }
                let now = Instant::now();
                over = (!link.borrow().in_call).then(|| over.unwrap_or(now));
                if over.is_some_and(|at| now >= at + AFTER_CALL) {
                    return Ok(());
                }
            }
        }
    }
}

async fn run(mut link: watch::Receiver<HfpLink>, mut shutdown: Shutdown) {
    let calls = async {
        while call_is(&mut link, true).await {
            let heard = match open_monitor() {
                Ok(fd) => listen(&fd, &mut link).await,
                Err(e) => Err(e),
            };
            if let Err(e) = heard {
                tracing::info!(error = %e, "the radio cannot be listened to in this call");
                if !call_is(&mut link, false).await {
                    return;
                }
            }
        }
    };
    tokio::select! {
        () = calls => {}
        _ = shutdown.wait() => {}
    }
}

/// Starts the listener. After a panic it begins again.
pub(crate) fn spawn(link: watch::Receiver<HfpLink>, shutdown: Shutdown) {
    let stop = shutdown.clone();
    tokio::spawn(keep_running("radio log", shutdown, move || {
        run(link.clone(), stop.clone())
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the filter on a packet of this kind: how much of it is handed over.
    fn taken(kind: u16) -> u32 {
        let steps = filter();
        let (mut at, seen) = (0, u32::from(kind.swap_bytes()));
        loop {
            let step = steps[at];
            at += 1;
            match step.code {
                0x15 if step.k == seen => at += usize::from(step.jt),
                0x06 => return step.k,
                _ => {}
            }
        }
    }

    #[test]
    fn only_the_radio_itself_and_the_heads_of_sound_come_through() {
        for kind in 0..=20 {
            let want = match kind {
                2 | 3 => PACKET as u32,
                6 | 7 => 9,
                _ => 0,
            };
            assert_eq!(taken(kind), want, "kind {kind}");
        }
    }
}
