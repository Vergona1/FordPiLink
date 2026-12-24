//! Command line: `carlink-shell [--ipc ADDR] [--config PATH] [--size WxH] [--demo]
//! [--external-mode strip|transparent] [--fullscreen] [--tap-slop-px PX]
//! [--tap-max-s SECONDS] [--screen NAME]`.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;

use crate::screen::Screen;

/// Smallest and largest window edge accepted by `--size`.
pub const SIZE_RANGE: std::ops::RangeInclusive<u32> = 320..=4096;

/// Accepted `--tap-slop-px` values, pixels.
pub const TAP_SLOP_RANGE: std::ops::RangeInclusive<f32> = 2.0..=400.0;
/// Accepted `--tap-max-s` values, seconds.
pub const TAP_MAX_RANGE: std::ops::RangeInclusive<f32> = 0.2..=60.0;

/// How the window behaves while an external app (Waze, Maps, YouTube) is in front.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum ExternalMode {
    /// Shrink the window to the dock, so touches over the external app go to it.
    /// Needs the compositor to stack the shell like any other window.
    #[default]
    Strip,
    /// Keep the full-size window and let the external app show through its
    /// transparent centre (the first attempt; touches there reach the shell on
    /// Wayland unless the compositor routes them).
    Transparent,
}

/// Raw command line as clap sees it.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "carlink-shell",
    version,
    about = "FordPiLink on-screen UI (talks to carlinkd over loopback IPC)"
)]
pub struct Cli {
    /// Daemon IPC address, loopback only. Defaults to `shell.ipc_addr` in the
    /// configuration file.
    #[arg(long)]
    pub ipc: Option<String>,
    /// Configuration file (defaults to $CARLINK_CONFIG or /etc/carlink/carlink.toml).
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Window size bench-style, e.g. 1280x720. Ignored once the daemon reports a display.
    #[arg(long, value_name = "WxH")]
    pub size: Option<String>,
    /// Run with a built-in fake daemon (no Pi needed).
    #[arg(long)]
    pub demo: bool,
    /// Ask the window system for a fullscreen window (labwc on the Pi).
    #[arg(long)]
    pub fullscreen: bool,
    /// Window behaviour while an external app is in front.
    #[arg(long, value_enum, default_value_t = ExternalMode::Strip)]
    pub external_mode: ExternalMode,
    /// How far a finger may move between touch-down and lift and still count as a
    /// tap, in pixels (2 to 400). Default: 0.35 of the touch target.
    #[arg(long, value_name = "PX")]
    pub tap_slop_px: Option<f32>,
    /// How long a finger may stay down and still count as a tap, in seconds
    /// (0.2 to 60). Default: 5.
    #[arg(long, value_name = "SECONDS")]
    pub tap_max_s: Option<f32>,
    /// Screen to start on, to look at one screen on the bench. Only with --demo.
    #[arg(long, value_enum, value_name = "NAME", requires = "demo")]
    pub screen: Option<Screen>,
}

/// Validated options.
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    /// Daemon address from the command line, when given (loopback checked).
    pub ipc: Option<SocketAddr>,
    /// Configuration file, when given.
    pub config: Option<PathBuf>,
    /// Bench window size, `(width, height)` in pixels.
    pub size: Option<(u32, u32)>,
    /// Use the built-in fake daemon.
    pub demo: bool,
    /// Fullscreen window.
    pub fullscreen: bool,
    /// Window behaviour while an external app is in front.
    pub external_mode: ExternalMode,
    /// Tap movement allowance in pixels, when given (range checked).
    pub tap_slop_px: Option<f32>,
    /// Longest tap in seconds, when given (range checked).
    pub tap_max_s: Option<f32>,
    /// First screen of the demo, when given.
    pub screen: Option<Screen>,
}

/// Why the command line or the configuration was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArgError {
    /// The address is not `ip:port`.
    #[error("the daemon address must be ADDRESS:PORT, got {0:?}")]
    BadAddress(String),
    /// The address is not a loopback address; the daemon refuses to be reached elsewhere.
    #[error("the daemon address must be a loopback address, got {0}")]
    NotLoopback(SocketAddr),
    /// `--size` is not WxH within [`SIZE_RANGE`].
    #[error("--size must be WxH with both sides in 320..=4096, got {0:?}")]
    BadSize(String),
    /// `--tap-slop-px` is outside [`TAP_SLOP_RANGE`] or not a number.
    #[error("--tap-slop-px must be between 2 and 400 pixels, got {0}")]
    BadTapSlop(String),
    /// `--tap-max-s` is outside [`TAP_MAX_RANGE`] or not a number.
    #[error("--tap-max-s must be between 0.2 and 60 seconds, got {0}")]
    BadTapMax(String),
}

/// Parses a daemon address and refuses anything that is not loopback. Used for both
/// `--ipc` and `shell.ipc_addr`.
pub fn loopback_addr(text: &str) -> Result<SocketAddr, ArgError> {
    let addr: SocketAddr = text
        .trim()
        .parse()
        .map_err(|_| ArgError::BadAddress(text.to_owned()))?;
    if addr.ip().is_loopback() {
        Ok(addr)
    } else {
        Err(ArgError::NotLoopback(addr))
    }
}

impl Options {
    /// Parses and validates the given arguments (first item is the program name).
    pub fn parse_from<I, T>(args: I) -> Result<Self, Box<dyn std::error::Error + Send + Sync>>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let cli = Cli::try_parse_from(args)?;
        Ok(Self::from_cli(&cli)?)
    }

    /// Validates a parsed command line.
    pub fn from_cli(cli: &Cli) -> Result<Self, ArgError> {
        let ipc = match &cli.ipc {
            Some(text) => Some(loopback_addr(text)?),
            None => None,
        };
        let size = match &cli.size {
            Some(text) => Some(parse_size(text)?),
            None => None,
        };
        let tap_slop_px = match cli.tap_slop_px {
            Some(px) if px.is_finite() && TAP_SLOP_RANGE.contains(&px) => Some(px),
            Some(px) => return Err(ArgError::BadTapSlop(px.to_string())),
            None => None,
        };
        let tap_max_s = match cli.tap_max_s {
            Some(s) if s.is_finite() && TAP_MAX_RANGE.contains(&s) => Some(s),
            Some(s) => return Err(ArgError::BadTapMax(s.to_string())),
            None => None,
        };
        Ok(Self {
            ipc,
            config: cli.config.clone(),
            size,
            demo: cli.demo,
            fullscreen: cli.fullscreen,
            external_mode: cli.external_mode,
            tap_slop_px,
            tap_max_s,
            screen: cli.screen,
        })
    }

    /// The daemon address: `--ipc` when given, else `configured` (the value of
    /// `shell.ipc_addr`). The configured value gets the same loopback check.
    pub fn resolve_ipc(&self, configured: &str) -> Result<SocketAddr, ArgError> {
        match self.ipc {
            Some(addr) => Ok(addr),
            None => loopback_addr(configured),
        }
    }
}

/// Parses `WxH`, for example `800x480`.
pub fn parse_size(text: &str) -> Result<(u32, u32), ArgError> {
    let bad = || ArgError::BadSize(text.to_owned());
    let (w, h) = text.split_once(['x', 'X']).ok_or_else(bad)?;
    let w: u32 = w.trim().parse().map_err(|_| bad())?;
    let h: u32 = h.trim().parse().map_err(|_| bad())?;
    if SIZE_RANGE.contains(&w) && SIZE_RANGE.contains(&h) {
        Ok((w, h))
    } else {
        Err(bad())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(extra: &[&str]) -> Result<Options, ArgError> {
        let mut args = vec!["carlink-shell"];
        args.extend_from_slice(extra);
        let cli = Cli::try_parse_from(args).map_err(|e| ArgError::BadAddress(e.to_string()))?;
        Options::from_cli(&cli)
    }

    #[test]
    fn defaults() {
        let opts = parse(&[]).unwrap();
        assert_eq!(opts.ipc, None, "no --ipc: the config decides");
        assert!(!opts.demo && !opts.fullscreen);
        assert_eq!(opts.size, None);
        assert_eq!(opts.external_mode, ExternalMode::Strip);
    }

    #[test]
    fn demo_size_and_config() {
        let opts = parse(&["--demo", "--size", "1920x720", "--config", "x.toml"]).unwrap();
        assert!(opts.demo);
        assert_eq!(opts.size, Some((1920, 720)));
        assert_eq!(opts.config, Some(PathBuf::from("x.toml")));
    }

    #[test]
    fn refuses_non_loopback_ipc() {
        let err = parse(&["--ipc", "0.0.0.0:8790"]).unwrap_err();
        assert!(matches!(err, ArgError::NotLoopback(_)));
        assert!(parse(&["--ipc", "[::1]:8790"]).is_ok());
        assert!(matches!(
            parse(&["--ipc", "localhost"]).unwrap_err(),
            ArgError::BadAddress(_)
        ));
    }

    #[test]
    fn config_address_is_used_when_no_flag_is_given() {
        let opts = parse(&[]).unwrap();
        assert_eq!(
            opts.resolve_ipc("127.0.0.1:9100").unwrap(),
            "127.0.0.1:9100".parse().unwrap()
        );
    }

    #[test]
    fn flag_beats_the_config_address() {
        let opts = parse(&["--ipc", "127.0.0.1:8790"]).unwrap();
        assert_eq!(
            opts.resolve_ipc("127.0.0.1:9100").unwrap(),
            "127.0.0.1:8790".parse().unwrap()
        );
    }

    #[test]
    fn non_loopback_config_address_is_refused() {
        let opts = parse(&[]).unwrap();
        assert!(matches!(
            opts.resolve_ipc("0.0.0.0:8790").unwrap_err(),
            ArgError::NotLoopback(_)
        ));
        assert!(matches!(
            opts.resolve_ipc("not-an-address").unwrap_err(),
            ArgError::BadAddress(_)
        ));
        // A bad config value does not matter once the flag names the daemon.
        let flagged = parse(&["--ipc", "127.0.0.1:8790"]).unwrap();
        assert!(flagged.resolve_ipc("0.0.0.0:8790").is_ok());
    }

    #[test]
    fn external_mode_flag() {
        let opts = parse(&["--external-mode", "transparent"]).unwrap();
        assert_eq!(opts.external_mode, ExternalMode::Transparent);
        assert!(parse(&["--external-mode", "sideways"]).is_err());
    }

    #[test]
    fn tap_flags_are_range_checked() {
        let opts = parse(&[]).unwrap();
        assert_eq!((opts.tap_slop_px, opts.tap_max_s), (None, None));
        let opts = parse(&["--tap-slop-px", "30", "--tap-max-s", "2.5"]).unwrap();
        assert_eq!(opts.tap_slop_px, Some(30.0));
        assert_eq!(opts.tap_max_s, Some(2.5));
        assert!(matches!(
            parse(&["--tap-slop-px", "0"]).unwrap_err(),
            ArgError::BadTapSlop(_)
        ));
        assert!(matches!(
            parse(&["--tap-slop-px", "NaN"]).unwrap_err(),
            ArgError::BadTapSlop(_)
        ));
        assert!(matches!(
            parse(&["--tap-max-s", "0.05"]).unwrap_err(),
            ArgError::BadTapMax(_)
        ));
        assert!(matches!(
            parse(&["--tap-max-s", "inf"]).unwrap_err(),
            ArgError::BadTapMax(_)
        ));
        assert!(parse(&["--tap-max-s", "soon"]).is_err());
    }

    #[test]
    fn a_first_screen_is_for_the_demo_only() {
        let opts = parse(&["--demo", "--screen", "now-playing"]).unwrap();
        assert_eq!(opts.screen, Some(Screen::NowPlaying));
        assert!(parse(&["--screen", "settings"]).is_err());
    }

    #[test]
    fn size_bounds() {
        assert_eq!(parse_size("800X480").unwrap(), (800, 480));
        assert!(parse_size("800").is_err());
        assert!(parse_size("100x480").is_err());
        assert!(parse_size("800x99999").is_err());
        assert!(parse_size("axb").is_err());
    }

    #[test]
    fn parse_from_reports_clap_errors() {
        assert!(Options::parse_from(["carlink-shell", "--nope"]).is_err());
        assert!(Options::parse_from(["carlink-shell", "--demo"]).is_ok());
    }
}
