//! The carlink daemon: wires USB, iAP2, CarPlay, media, apps, phone, vehicle and assistant together.
//!
//! The wiring is described in `docs/ARCHITECTURE.md` section 6; [`daemon`]
//! follows it from top to bottom.

mod audio;
mod calls;
mod daemon;
mod hub;
mod input;
mod ipc;
mod link;
mod logging;
mod media;
mod network;
mod report;
mod settings;
mod shell;
mod simulate;
mod tls;
mod watch;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use carlink_core::Config;
use clap::Parser;

/// Presents the Pi to the car as a CarPlay phone and runs everything behind it.
#[derive(Debug, Parser)]
#[command(name = "carlinkd", version)]
struct Args {
    /// Configuration file (defaults to $CARLINK_CONFIG or /etc/carlink/carlink.toml).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Check the configuration file and exit.
    #[arg(long)]
    check_config: bool,
    /// Print a configuration file with every key and exit.
    #[arg(long)]
    print_default_config: bool,
    /// Run with a made-up car in place of the USB port.
    #[arg(long)]
    simulate: bool,
    /// Simulate for this many seconds, then exit with 0 when the session was complete.
    #[arg(long, value_name = "SECONDS")]
    simulate_for: Option<u64>,
}

fn main() -> ExitCode {
    match start(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Before the log exists this is the only place that can say it.
            let text = format!("{e:#}");
            eprintln!("carlinkd: {}", carlink_core::secret::redact(&text));
            ExitCode::FAILURE
        }
    }
}

#[allow(clippy::print_stdout)]
fn start(args: Args) -> anyhow::Result<()> {
    if args.print_default_config {
        print!("{}", Config::default().to_reference_file()?);
        return Ok(());
    }
    let path = args.config.unwrap_or_else(Config::default_path);
    let simulate = args.simulate || args.simulate_for.is_some();
    // A check of a file that is not there must not pass.
    let mut cfg = if args.check_config {
        Config::load(&path)
    } else {
        Config::load_or_default(&path)
    }
    .with_context(|| format!("loading {}", path.display()))?;
    let unknown = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| Config::unknown_keys(&text).ok())
        .unwrap_or_default();
    if args.check_config {
        for key in &unknown {
            println!("warning: unknown key {key}");
        }
        println!("{}: OK", path.display());
        return Ok(());
    }

    logging::init(&cfg.general.log_level);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), config = %path.display(), "starting carlinkd");
    for key in &unknown {
        tracing::warn!(key, "unknown configuration key");
    }
    if simulate {
        cfg = simulate::prepare(cfg)?;
    }
    let saved = settings::overlay(&mut cfg);
    tls::install();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("carlinkd")
        .enable_all()
        .build()?;
    let result = runtime.block_on(daemon::run(
        cfg,
        daemon::Options {
            simulate,
            simulate_for: args.simulate_for.map(Duration::from_secs),
            saved,
        },
    ));
    // Blocking reads that still wait must not hold up the exit.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}
