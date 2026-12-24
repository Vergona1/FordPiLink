//! Starts the car screen program and keeps it running (`shell.spawn`).

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use carlink_core::{Config, Shutdown};
use tokio::process::Command;

/// First and longest pause before the shell is started again.
const RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));

/// A shell that ran this long starts with the short pause again.
const STABLE: Duration = Duration::from_secs(60);

/// Runs `shell.command` until shutdown.
pub async fn keep_running(cfg: Arc<Config>, mut shutdown: Shutdown) {
    let mut pause = RETRY.0;
    let mut told = false;
    loop {
        let mut command = Command::new(&cfg.shell.command);
        command
            .arg("--ipc")
            .arg(&cfg.shell.ipc_addr)
            .env("WAYLAND_DISPLAY", &cfg.media.wayland_display)
            .env("XDG_SESSION_TYPE", "wayland")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        if let Some(dir) = &cfg.media.xdg_runtime_dir {
            command.env("XDG_RUNTIME_DIR", dir);
        }
        let started = tokio::time::Instant::now();
        match command.spawn() {
            Ok(mut child) => {
                told = false;
                tokio::select! {
                    () = shutdown.wait() => {
                        let _ = child.kill().await;
                        return;
                    }
                    ended = child.wait() => match ended {
                        Ok(status) => tracing::warn!(%status, "the shell ended; starting it again"),
                        Err(e) => tracing::warn!(error = %e, "waiting for the shell failed"),
                    }
                }
            }
            Err(e) if !told => {
                told = true;
                tracing::warn!(
                    command = %cfg.shell.command.display(),
                    error = %e,
                    "the shell does not start; trying again"
                );
            }
            Err(_) => {}
        }
        if started.elapsed() >= STABLE {
            pause = RETRY.0;
        }
        tokio::select! {
            () = shutdown.wait() => return,
            () = tokio::time::sleep(pause) => pause = (pause * 2).min(RETRY.1),
        }
    }
}
