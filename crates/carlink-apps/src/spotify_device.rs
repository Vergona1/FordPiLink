//! Plain logic of the in-process Spotify Connect device (spec 06 section 2).
//!
//! The device itself (`connect.rs`) only exists with the cargo feature
//! `librespot`, because librespot's TLS stack needs a C compiler for the
//! target. Everything in this module is free of librespot types, so it is
//! compiled and unit tested in every build: where the device keeps its
//! files, how its audio leaves the process, the bitrate choice, the
//! reconnect schedule and the PCM byte order.

use std::path::{Path, PathBuf};
use std::time::Duration;

use carlink_core::config::Config;

/// Sample rate of librespot's decoded audio, Hz.
pub const SAMPLE_RATE: u32 = 44_100;

/// Channels of librespot's decoded audio.
pub const CHANNELS: u8 = 2;

/// Port of the loopback redirect used for the device sign-in. It is the port
/// registered for the client id librespot signs in with.
pub const DEVICE_LOGIN_PORT: u16 = 5588;

/// Path of the loopback redirect used for the device sign-in.
pub const DEVICE_LOGIN_PATH: &str = "/login";

/// Scopes asked for at the device sign-in. `streaming` is the one the
/// access-point login needs; the others let the Spotify apps show and control
/// the device like any other player.
pub const DEVICE_SCOPES: &str = "streaming user-read-playback-state user-modify-playback-state user-read-currently-playing user-read-private playlist-read-private playlist-read-collaborative user-library-read user-top-read user-read-recently-played";

/// Toast shown when the device has no usable sign-in.
pub fn not_signed_in_toast(device_name: &str) -> String {
    format!("Spotify: open the Spotify app on your phone and pick \"{device_name}\" as the device")
}

/// Toast shown after a sign-in that ended the daemon.
pub const NOT_PREMIUM_TOAST: &str = "Spotify needs Premium. The sign-in was not kept";

/// A session that stayed up this long resets the reconnect schedule.
pub const STABLE_SESSION: Duration = Duration::from_secs(60);

/// The redirect URI of the device sign-in.
pub fn device_redirect_uri() -> String {
    format!("http://127.0.0.1:{DEVICE_LOGIN_PORT}{DEVICE_LOGIN_PATH}")
}

/// Directory with the device's state: librespot's `credentials.json` and
/// `volume`, and the refresh token of the device sign-in. Owner-only files
/// under the daemon's data directory.
pub fn state_dir(cfg: &Config) -> PathBuf {
    cfg.general.data_dir.join("spotify")
}

/// librespot's reusable-credentials file inside [`state_dir`].
pub fn credentials_file(dir: &Path) -> PathBuf {
    dir.join("credentials.json")
}

/// The refresh token of the device sign-in inside [`state_dir`].
pub fn refresh_token_file(dir: &Path) -> PathBuf {
    dir.join("oauth_refresh_token")
}

/// The Web API client ID given on the setup page, inside [`state_dir`]. Not a
/// secret; it wins over `apps.spotify.client_id`.
pub fn web_client_id_file(cfg: &Config) -> PathBuf {
    state_dir(cfg).join("web_client_id")
}

/// There while a new sign-in is tried and not known to work, inside
/// [`state_dir`]. librespot ends the process for an account without Premium;
/// the next start finds this file and can say what happened.
pub fn trying_file(dir: &Path) -> PathBuf {
    dir.join("trying_sign_in")
}

/// The bitrate librespot is asked for: one of 96, 160 or 320 kbit/s. Other
/// configured values pick the next supported one at or below them (and 96
/// for anything lower).
pub fn bitrate_kbps(configured: u32) -> u32 {
    match configured {
        320.. => 320,
        160..=319 => 160,
        _ => 96,
    }
}

/// A stable device id for a device name: 40 hex characters, the same after
/// every restart, so Spotify sees one device and not a new one per boot.
pub fn device_id(name: &str) -> String {
    let mut id = crate::encode::sha256_hex(format!("carlink-spotify-device:{name}").as_bytes());
    id.truncate(40);
    id
}

/// Wait before the next connection attempt after `failures` attempts in a
/// row that did not give a stable session: 1, 2, 5, 10, 30, then 60 seconds.
pub fn reconnect_delay(failures: u32) -> Duration {
    const STEPS_S: [u64; 6] = [1, 2, 5, 10, 30, 60];
    let index = failures.saturating_sub(1).min(5) as usize;
    Duration::from_secs(STEPS_S[index])
}

/// The same when the network failed and not the sign-in. The music at the start of
/// the car waits for this, and the internet may come minutes later.
pub fn network_delay(failures: u32) -> Duration {
    reconnect_delay(failures).min(Duration::from_secs(10))
}

/// Whether a failed token request means that the stored sign-in is void, and
/// not that the network or Spotify had a problem.
pub fn sign_in_is_void(error: &str) -> bool {
    error.contains("invalid_grant")
}

/// Arguments of the `pw-cat` child that plays the device's audio: headerless
/// 44.1 kHz signed 16-bit stereo from stdin into the media sink. PipeWire
/// resamples to the graph rate.
pub fn pw_cat_args(sink: &str) -> Vec<String> {
    vec![
        "--playback".into(),
        "--raw".into(),
        "--target".into(),
        sink.into(),
        "--rate".into(),
        SAMPLE_RATE.to_string(),
        "--channels".into(),
        CHANNELS.to_string(),
        "--format".into(),
        "s16".into(),
        "-".into(),
    ]
}

/// Writes samples as little-endian bytes into `out`, replacing its content.
/// The buffer is reused between packets, so steady playback allocates nothing.
pub fn s16le_into(samples: &[i16], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(samples.len() * 2);
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_is_one_of_the_three_spotify_offers() {
        assert_eq!(bitrate_kbps(96), 96);
        assert_eq!(bitrate_kbps(160), 160);
        assert_eq!(bitrate_kbps(320), 320);
        assert_eq!(bitrate_kbps(0), 96);
        assert_eq!(bitrate_kbps(128), 96);
        assert_eq!(bitrate_kbps(256), 160);
        assert_eq!(bitrate_kbps(1411), 320);
    }

    #[test]
    fn reconnect_schedule_grows_and_is_capped() {
        let waits: Vec<u64> = (0..9).map(|n| reconnect_delay(n).as_secs()).collect();
        assert_eq!(waits, vec![1, 1, 2, 5, 10, 30, 60, 60, 60]);
        assert_eq!(reconnect_delay(u32::MAX).as_secs(), 60);
    }

    #[test]
    fn only_a_refused_token_ends_the_sign_in() {
        assert!(sign_in_is_void(
            "Failed to exchange code for access token (Server returned error response: \
             invalid_grant: Refresh token revoked)"
        ));
        assert!(!sign_in_is_void(
            "Failed to exchange code for access token (Request failed)"
        ));
    }

    #[test]
    fn pw_cat_plays_raw_cd_audio_into_the_named_sink() {
        let args = pw_cat_args("carlink_media");
        assert_eq!(args[0], "--playback");
        assert!(args.contains(&"--raw".to_string()));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--target" && w[1] == "carlink_media")
        );
        assert!(args.windows(2).any(|w| w[0] == "--rate" && w[1] == "44100"));
        assert!(args.windows(2).any(|w| w[0] == "--channels" && w[1] == "2"));
        assert!(args.windows(2).any(|w| w[0] == "--format" && w[1] == "s16"));
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn samples_are_little_endian_and_the_buffer_is_reused() {
        let mut out = vec![9u8; 64];
        s16le_into(&[1, -2, 0x1234], &mut out);
        assert_eq!(out, vec![0x01, 0x00, 0xfe, 0xff, 0x34, 0x12]);
        s16le_into(&[], &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn device_id_is_stable_hex() {
        let id = device_id("Bronco");
        assert_eq!(id.len(), 40);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(id, device_id("Bronco"));
        assert_ne!(id, device_id("Bronco 2"));
    }

    #[test]
    fn state_lives_under_the_data_directory() {
        let cfg = Config::default();
        let dir = state_dir(&cfg);
        assert!(dir.starts_with(&cfg.general.data_dir));
        assert_eq!(
            credentials_file(&dir).file_name().unwrap(),
            "credentials.json"
        );
        assert_ne!(credentials_file(&dir), refresh_token_file(&dir));
        assert!(web_client_id_file(&cfg).starts_with(&dir));
        assert!(not_signed_in_toast("Bronco").contains("\"Bronco\""));
        assert_eq!(device_redirect_uri(), "http://127.0.0.1:5588/login");
    }
}
