//! `--simulate`: the whole daemon with a made-up car (ARCHITECTURE 5.10).

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use carlink_airplay::testing::{
    AreaRequests, FakeCar as CarPlayCar, FakeCarHandle, FakeCarOptions,
};
use carlink_core::config::services::CaptureBackend;
use carlink_core::transport::BYTE_PIPE_DEPTH;
use carlink_core::{BytePipe, CarPlayStartHint, Config, CoreEvent, LinkPhase, NetLink, Shutdown};
use carlink_iap2::testing::{FakeCar as Iap2Car, FakeCarOptions as Iap2Options};
use carlink_usb::{CarShape, CarUsbInfo, HostEnd, HostSession};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, watch};

use crate::link::Milestones;

/// Moves every file of the real car's state to `<temp>/carlink-sim` and picks
/// the test picture where there is no compositor.
pub fn prepare(cfg: Config) -> anyhow::Result<Config> {
    let to = std::env::temp_dir().join("carlink-sim");
    std::fs::create_dir_all(&to).with_context(|| format!("creating {}", to.display()))?;
    let mut cfg = moved(&cfg, &to)?;
    let socket = cfg
        .media
        .xdg_runtime_dir
        .clone()
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(Into::into))
        .map(|dir| dir.join(&cfg.media.wayland_display));
    if !socket.is_some_and(|s| s.exists()) {
        cfg.media.capture = CaptureBackend::TestPattern;
    }
    tracing::info!(
        state = %to.display(),
        capture = ?cfg.media.capture,
        "simulating a car; the state of the real one is not touched"
    );
    Ok(cfg)
}

/// `cfg` with every path below its data directory, or below the standard one,
/// moved to `to`. Working on the file form catches keys added later too.
fn moved(cfg: &Config, to: &Path) -> anyhow::Result<Config> {
    let slashes = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let from = [
        slashes(&cfg.general.data_dir),
        slashes(&Config::default().general.data_dir),
    ];
    let to = slashes(to);
    let mut value: toml::Value = toml::from_str(&cfg.to_toml_string()?)?;
    move_paths(&mut value, &from, &to);
    let mut out = Config::from_toml_str(&toml::to_string(&value)?)?;
    // The gadget and the sockets of a daemon that really runs live here.
    out.general.runtime_dir = Path::new(&to).join("run");
    if !out.general.log_dir.starts_with(&to) {
        out.general.log_dir = Path::new(&to).join("log");
    }
    Ok(out)
}

fn move_paths(value: &mut toml::Value, from: &[String], to: &str) {
    match value {
        toml::Value::String(text) => {
            let path = text.replace('\\', "/");
            let rest = from
                .iter()
                .find_map(|dir| path.strip_prefix(dir.trim_end_matches('/')))
                .filter(|rest| rest.is_empty() || rest.starts_with('/'));
            if let Some(rest) = rest {
                *text = format!("{to}{rest}");
            }
        }
        toml::Value::Array(items) => items.iter_mut().for_each(|v| move_paths(v, from, to)),
        toml::Value::Table(table) => {
            for (_, v) in table.iter_mut() {
                move_paths(v, from, to);
            }
        }
        _ => {}
    }
}

/// Reads `--simulate-size`, for example `1920x720`.
pub fn parse_size(text: &str) -> Result<(u32, u32), String> {
    let size = text
        .split_once('x')
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
    match size {
        Some((w @ 320..=3840, h @ 240..=2160)) => Ok((w, h)),
        _ => Err("write it like 1920x720".to_owned()),
    }
}

/// The parts of a wide screen that the made-up car gives us: first the small one, then
/// all of it. A smaller screen has only one size.
fn view_areas(width_px: u32, height_px: u32) -> Vec<(u32, u32, u32, u32)> {
    if width_px < 1700 {
        return Vec::new();
    }
    let small = width_px * 1334 / 1920 / 2 * 2;
    vec![(0, 0, small, height_px), (0, 0, width_px, height_px)]
}

/// The CarPlay half of the made-up car, on loopback.
pub struct Car {
    carplay: FakeCarHandle,
}

impl Car {
    /// Opens the car's loopback ports.
    pub async fn start((width_px, height_px): (u32, u32)) -> anyhow::Result<Self> {
        let options = FakeCarOptions {
            width_px,
            height_px,
            view_areas: view_areas(width_px, height_px),
            area_requests: AreaRequests::Follows,
            ..FakeCarOptions::default()
        };
        let carplay = CarPlayCar::start_with(options)
            .await
            .context("starting the simulated car")?;
        Ok(Self { carplay })
    }

    /// Where the daemon finds it.
    pub fn hint(&self) -> CarPlayStartHint {
        CarPlayStartHint {
            addresses: vec!["127.0.0.1".to_owned()],
            port: Some(self.carplay.control_port),
            ..CarPlayStartHint::default()
        }
    }

    /// What was wrong with the CarPlay session, as the car saw it.
    fn complaints(&self) -> Vec<String> {
        let seen = self.carplay.observed();
        let mut out = seen.violations;
        if seen.bad_video_frames > 0 {
            out.push(format!(
                "{} undecodable video frames",
                seen.bad_video_frames
            ));
        }
        out
    }
}

/// Reads `--simulate-drive`: NMEA sentences, one group for each second, with an
/// empty line between groups.
pub fn read_drive(path: &std::path::Path) -> anyhow::Result<VecDeque<Vec<String>>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading the drive {}", path.display()))?;
    let drive = drive_groups(&text);
    anyhow::ensure!(!drive.is_empty(), "the drive has no sentences");
    Ok(drive)
}

fn drive_groups(text: &str) -> VecDeque<Vec<String>> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    lines
        .split(|line| line.is_empty())
        .filter(|group| !group.is_empty())
        .map(|group| group.iter().map(|&line| line.to_owned()).collect())
        .collect()
}

/// Stands in for the USB side: one host phase that lasts until shutdown.
pub async fn usb(
    sessions: mpsc::Sender<HostSession>,
    drive: VecDeque<Vec<String>>,
    mut shutdown: Shutdown,
) {
    let (phone, car) = BytePipe::pair(BYTE_PIPE_DEPTH);
    let options = Iap2Options {
        offer_carplay_start: true,
        location: true,
        vehicle_status: true,
        drive,
        ..Iap2Options::default()
    };
    let car_task = tokio::spawn(Iap2Car::new(options).run(car, Some(Duration::from_secs(1))));
    let (ended_tx, ended) = watch::channel(None);
    let (_reattached_tx, reattached) = mpsc::channel(1);
    let session = HostSession {
        iap2: phone,
        net: NetLink {
            ifname: "sim0".to_owned(),
            ifindex: 0,
            mac: [0x02, 0, 0, 0, 0, 0x01],
        },
        car: CarUsbInfo {
            vid: 0,
            pid: 0,
            interfaces: Vec::new(),
            speed: None,
            shape: CarShape {
                iap2: None,
                ncm: None,
            },
            sysfs_path: "simulated".to_owned(),
        },
        ended,
        reattached,
    };
    if sessions.send(session).await.is_ok() {
        shutdown.wait().await;
    }
    ended_tx.send_replace(Some(HostEnd::Shutdown));
    car_task.abort();
}

/// Watches the session for `time` and says what was missing or wrong.
pub async fn judge(
    car: &Car,
    mut events: Receiver<CoreEvent>,
    seen: &Milestones,
    time: Duration,
) -> Vec<String> {
    let mut streamed = false;
    let _ = tokio::time::timeout(time, async {
        loop {
            match events.recv().await {
                Ok(CoreEvent::Link(link)) if link.phase == LinkPhase::Streaming => streamed = true,
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => std::future::pending::<()>().await,
            }
        }
    })
    .await;
    let mut missing: Vec<String> = [
        ("the CarPlay stream", streamed),
        ("iAP2 ready", seen.ready.load(Ordering::Relaxed)),
        ("a GPS sentence", seen.nmea.load(Ordering::Relaxed)),
        (
            "a vehicle status",
            seen.vehicle_status.load(Ordering::Relaxed),
        ),
    ]
    .into_iter()
    .filter(|(_, ok)| !ok)
    .map(|(what, _)| format!("missing: {what}"))
    .collect();
    missing.extend(car.complaints());
    missing
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_file_is_split_at_empty_lines() {
        let drive = drive_groups("\r\n$A*1\r\n$B*2\r\n\r\n\n$C*3\n");
        assert_eq!(drive, [vec!["$A*1", "$B*2"], vec!["$C*3"]]);
    }

    #[test]
    fn a_simulation_never_touches_the_real_state() {
        let mut cfg = Config::default();
        cfg.general.data_dir = "/data/car".into();
        cfg.carplay.pairing_store_path = "/data/car/pairings.json".into();
        cfg.general.log_dir = "/var/log/elsewhere".into();
        let out = moved(&cfg, Path::new("/tmp/sim")).unwrap();
        let text = out.to_toml_string().unwrap();
        assert!(!text.contains("/var/lib/carlink"), "{text}");
        assert!(!text.contains("/data/car"), "{text}");
        assert_eq!(
            out.carplay.pairing_store_path,
            Path::new("/tmp/sim/pairings.json")
        );
        assert!(out.general.log_dir.starts_with("/tmp/sim"));
        // Paths that are not state stay.
        assert_eq!(out.shell.command, cfg.shell.command);
        assert_eq!(out.general.secrets_dir, cfg.general.secrets_dir);
    }
}
