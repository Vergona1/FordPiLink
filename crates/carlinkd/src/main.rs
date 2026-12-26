//! The carlink daemon: wires USB, iAP2, CarPlay, media, apps, phone, vehicle and assistant together.
//!
//! The wiring is described in `docs/ARCHITECTURE.md` section 6; [`daemon`]
//! follows it from top to bottom.

mod audio;
mod calls;
mod daemon;
mod flush;
mod handover;
mod hub;
mod input;
mod ipc;
mod link;
mod logging;
mod media;
mod pair;
mod phone_sound;
mod places;
mod report;
mod resume;
mod settings;
mod setup;
mod shell;
mod simulate;
mod tasks;
mod tls;
mod watch;
mod watchdog;
mod wifi;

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
    /// Screen of the made-up car.
    #[arg(long, value_name = "WxH", value_parser = simulate::parse_size, default_value = "800x480")]
    simulate_size: (u32, u32),
    /// Drives the made-up car: a file with NMEA sentences, one group for each second,
    /// with an empty line between groups.
    #[arg(long, value_name = "FILE", requires = "simulate")]
    simulate_drive: Option<PathBuf>,
    /// Pair a phone from this terminal; the daemon must be running.
    #[arg(long)]
    pair_phone: bool,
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
    let watchdog = watchdog::Notifier::from_env();
    if args.print_default_config {
        print!("{}", Config::default().to_reference_file()?);
        return Ok(());
    }
    let path = args.config.unwrap_or_else(Config::default_path);
    let simulate = args.simulate || args.simulate_for.is_some();
    // The check is strict, also about a file that is not there. The daemon
    // starts with any file: nobody can repair it in the truck.
    let (mut cfg, problems) = if args.check_config {
        let cfg = Config::load(&path).with_context(|| format!("loading {}", path.display()))?;
        (cfg, Vec::new())
    } else {
        Config::load_forgiving(&path)
    };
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
    cfg.use_last_screen();

    if args.pair_phone {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(pair::run(&cfg.shell.ipc_addr));
    }

    logging::init(&cfg.general.log_level);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), config = %path.display(), "starting carlinkd");
    // Without this a panic misses the log format and its redaction.
    std::panic::set_hook(Box::new(|info| tracing::error!("{info}")));
    for problem in &problems {
        tracing::error!("configuration: {problem}; using the default");
    }
    for key in &unknown {
        tracing::warn!(key, "unknown configuration key");
    }
    if simulate {
        cfg = simulate::prepare(cfg)?;
    }
    let (saved, damaged) = settings::overlay(&mut cfg);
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
            simulate_size: args.simulate_size,
            simulate_drive: args.simulate_drive,
            saved,
            damaged_config: damaged || !problems.is_empty(),
            watchdog,
        },
    ));
    // Blocking reads that still wait must not hold up the exit.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}
