//! The Pi in the device list of the Spotify app (zeroconf, cargo feature
//! `librespot`).
//!
//! A phone on the same Wi-Fi finds the car by mDNS. When the owner picks it,
//! the Spotify app hands over credentials for their account, encrypted for this
//! device, and nothing has to be typed. The announcement goes through the
//! avahi-daemon that already runs on the Pi; it follows the network interfaces
//! by itself. When avahi goes away, the discovery starts again.
//!
//! The small HTTP server behind the announcement listens on a random port on
//! every interface: librespot-discovery offers no choice. It only takes the
//! encrypted credentials.

use std::time::{Duration, Instant};

use carlink_core::shutdown::Shutdown;
use futures_util::StreamExt;
use librespot_core::SessionConfig;
use librespot_discovery::{Credentials, DeviceType, Discovery};

use crate::spotify_device as plan;

/// How long the announcement gets to be taken back.
const GOODBYE: Duration = Duration::from_secs(2);

/// Announces the device until `stop` fires and gives every sign-in to `on`.
/// Never fails: whatever is missing is tried again with a growing delay.
pub(crate) async fn run(device_name: &str, on: impl Fn(Credentials), mut stop: Shutdown) {
    let mut failures: u32 = 0;
    loop {
        let started = Instant::now();
        let builder = Discovery::builder(
            plan::device_id(device_name),
            SessionConfig::default().client_id,
        )
        .name(device_name.to_string())
        .device_type(DeviceType::Automobile);
        match builder.launch() {
            Ok(mut discovery) => {
                tracing::info!("the Spotify app can find the car on this Wi-Fi");
                let stopping = loop {
                    tokio::select! {
                        _ = stop.wait() => break true,
                        found = discovery.next() => match found {
                            Some(credentials) => {
                                tracing::info!("the car was picked in the Spotify app");
                                on(credentials);
                            }
                            None => break false,
                        },
                    }
                };
                let _ = tokio::time::timeout(GOODBYE, discovery.shutdown()).await;
                if stopping {
                    return;
                }
            }
            Err(e) => tracing::debug!(error = %e, "Spotify discovery did not start"),
        }
        failures = if started.elapsed() >= plan::STABLE_SESSION {
            1
        } else {
            failures.saturating_add(1)
        };
        let wait = plan::reconnect_delay(failures);
        if failures == 1 {
            tracing::warn!("the Spotify app cannot find the car now; trying again");
        }
        tokio::select! {
            _ = stop.wait() => return,
            _ = tokio::time::sleep(wait) => {}
        }
    }
}
