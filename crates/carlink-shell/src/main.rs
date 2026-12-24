//! `carlink-shell` binary entry point. See `args` for the command line.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use carlink_core::config::Config;
use tracing_subscriber::EnvFilter;

use carlink_shell::app::{ShellApp, bench_size, demo_app};
use carlink_shell::args::Options;
use carlink_shell::ipc_client::Wake;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let options = Options::parse_from(std::env::args()).map_err(|e| anyhow!("{e}"))?;
    let config = Arc::new(load_config(&options)?);
    // The daemon address: `--ipc` when given, else `shell.ipc_addr`. Both must be loopback.
    let ipc: Option<SocketAddr> = if options.demo {
        None
    } else {
        Some(
            options
                .resolve_ipc(&config.shell.ipc_addr)
                .map_err(|e| anyhow!("{e}"))?,
        )
    };
    let size = bench_size(&options, &config);
    tracing::info!(
        demo = options.demo,
        width = size.0,
        height = size.1,
        external_mode = ?options.external_mode,
        ipc = ?ipc,
        "starting carlink-shell"
    );

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(config.shell.title.as_str())
        .with_app_id("carlink-shell")
        .with_decorations(false)
        .with_inner_size([size.0 as f32, size.1 as f32])
        .with_transparent(true);
    if options.fullscreen {
        viewport = viewport.with_fullscreen(true);
    }
    let mut native = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    // A fully covered window must not block the UI thread in a buffer swap; the
    // queue from the daemon is bounded either way.
    native.glow_options.vsync = false;

    let demo = options.demo;
    eframe::run_native(
        "carlink-shell",
        native,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            carlink_shell::theme::install_fonts(&ctx);
            let app = if demo {
                demo_app(&options, Arc::clone(&config))
            } else {
                let wake: Wake = Arc::new(move || ctx.request_repaint());
                let addr = ipc.ok_or_else(|| {
                    Box::<dyn std::error::Error + Send + Sync>::from("no daemon address")
                })?;
                let transport = ShellApp::daemon_transport(addr, wake)
                    .map_err(|e| Box::<dyn std::error::Error + Send + Sync>::from(e.to_string()))?;
                ShellApp::new(&options, Arc::clone(&config), transport)
            };
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow!("the window stopped: {e}"))
    .context("running the shell window")
}

/// Loads the configuration from `--config`, `CARLINK_CONFIG`, or the default path.
/// A missing file is not an error: the built-in defaults are used.
fn load_config(options: &Options) -> Result<Config> {
    let path = options.config.clone().unwrap_or_else(Config::default_path);
    let mut config =
        Config::load_or_default(&path).with_context(|| format!("reading {}", path.display()))?;
    config.use_last_screen();
    Ok(config)
}
