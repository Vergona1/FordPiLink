//! `carlink-probe`: the first program that runs in the truck.
//!
//! It presents the iPhone identity, logs every control request with a
//! monotonic millisecond stamp, ACKs the role switch and samples the Pi's power
//! while the car may cut VBUS. Usage on the Pi, as root:
//!
//! ```text
//! carlink-probe --no-switch          # stay a device after the ACK, sample, exit
//! carlink-probe --switch             # also flip to host and list the car's interfaces
//! carlink-probe --role-test          # no car: become host and device again, show the port
//! carlink-probe --config /etc/carlink/carlink.toml --switch
//! ```
//!
//! The log is written to stderr and to `usb.power.probe_log_path` (fsynced per
//! line). The summary is printed to stdout.

#![allow(clippy::print_stdout)]

use std::path::PathBuf;

use anyhow::{Context, bail};
use carlink_core::config::Config;
use carlink_usb::probe_log::{interval_warning, power_verdict};
use carlink_usb::probe_types::{ProbeMode, ProbeReport};
use clap::Parser;

/// Command-line flags.
#[derive(Debug, Parser)]
#[command(
    name = "carlink-probe",
    about = "Presents the iPhone identity and logs the car's USB requests"
)]
struct Args {
    /// Configuration file (defaults to /etc/carlink/carlink.toml or $CARLINK_CONFIG).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Stay a USB device after the ACK (sample the power window, then exit).
    #[arg(long, conflicts_with = "switch")]
    no_switch: bool,
    /// Flip to host after the ACK and list the car's interfaces.
    #[arg(long)]
    switch: bool,
    /// Without a car: become USB host and device again and show the port. Stop
    /// carlinkd first.
    #[arg(long, conflicts_with_all = ["switch", "no_switch"])]
    role_test: bool,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    let path = args.config.clone().unwrap_or_else(Config::default_path);
    let cfg =
        Config::load_or_default(&path).with_context(|| format!("loading {}", path.display()))?;
    for key in Config::unknown_keys(&std::fs::read_to_string(&path).unwrap_or_default())
        .unwrap_or_default()
    {
        eprintln!("carlink-probe: warning: unknown configuration key {key}");
    }
    let mode = if args.switch {
        ProbeMode::Switch
    } else {
        ProbeMode::NoSwitch
    };
    if !cfg!(target_os = "linux") {
        bail!("carlink-probe needs Linux (run it on the Raspberry Pi)");
    }
    if args.role_test {
        for line in role_test(&cfg)? {
            println!("{line}");
        }
        return Ok(());
    }
    let report = probe_run(&cfg, mode)?;
    println!("carlink-probe summary");
    println!("  previous run : {}", report.previous_run);
    match report.ack_ms {
        Some(ms) => println!("  role switch  : ACKed at t={ms} ms"),
        None => println!("  role switch  : not requested by the car (no 40 51 wValue=1)"),
    }
    match report.min_ext5v {
        Some(v) => println!("  EXT5V_V min  : {v:.4} V in the window"),
        None => println!("  EXT5V_V min  : not readable (vcgencmd missing?)"),
    }
    println!("  VBUS verdict : {}", power_verdict(report.min_ext5v));
    if report.ack_ms.is_some() {
        if let Some(mean) = report.mean_interval_ms {
            println!("  sampled every: {mean:.1} ms (mean)");
        }
        if let Some(w) = interval_warning(report.mean_interval_ms, cfg.usb.power.probe_sample_ms) {
            println!("  WARNING      : {w}");
        }
    }
    match &report.car {
        Some(car) => println!("  car          : {car}"),
        None if mode == ProbeMode::Switch => println!("  car          : not seen after the flip"),
        None => {}
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn probe_run(cfg: &Config, mode: ProbeMode) -> anyhow::Result<ProbeReport> {
    let stop = carlink_usb::probe::install_signal_handlers();
    carlink_usb::probe::run(cfg, mode, stop).context("probe run")
}

#[cfg(target_os = "linux")]
fn role_test(cfg: &Config) -> anyhow::Result<Vec<String>> {
    carlink_usb::probe::role_test(&cfg.usb).context("role test")
}

#[cfg(not(target_os = "linux"))]
fn role_test(_cfg: &Config) -> anyhow::Result<Vec<String>> {
    bail!("carlink-probe needs Linux")
}

#[cfg(not(target_os = "linux"))]
fn probe_run(_cfg: &Config, _mode: ProbeMode) -> anyhow::Result<ProbeReport> {
    bail!("carlink-probe needs Linux")
}
