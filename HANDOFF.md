# Handoff (2026-12-23)

## Goal
- A Pi 5 (8 GB) stays in a 2022 Ford Bronco Wildtrak. The car sees it as an iPhone over one USB cable that also powers it.
- iPhone pairs to the Pi over Bluetooth for calls. The Pi uses the car's Starlink Wi-Fi.
- Waze / Google Maps (Waydroid), Spotify, YouTube. A passenger types while driving.
- The Sync voice button opens our own assistant: speech to `gpt-live-transcribe`, tool calls and web search by `gpt-6-luna`, spoken reply. The owner supplies the API key on the device.
- Car data is read for the assistant, fuel routing and location.
- Everything in Rust, low RAM use (the Android location helper is the one exception).
- CarPlay device name, Bluetooth name and UI title should be "FordPiLink".

## Status
- `carlink-core` plus nine feature crates are written. Workspace tests pass on Windows (1,191 passed, 1 ignored) and `cargo check --target aarch64-unknown-linux-gnu` succeeds.
- Open audit findings: [docs/AUDIT-FINDINGS.md](docs/AUDIT-FINDINGS.md). iap2 and phone passed. airplay is the most important to check.
- Not started: `carlinkd` (6-line skeleton), install script, systemd units, `carlinkd --simulate`, Android mock-location helper, Waydroid setup.
- Never run on the Pi or in the car.

## Next steps
1. Audit and fix airplay and apps, then the other failed crates.
2. Write `carlinkd` and the `deploy/` install files; apply the device name.
3. Run fmt, clippy, tests and the aarch64 check; then build on the Pi.
4. Run `carlink-probe` in the car to see whether the Pi survives the USB role switch. The truck may cut power at that moment, which would need a battery hold-up or a second power feed.

## Device state
- Raspberry Pi OS (Debian 13 trixie), updated 2026-12-23, user `pi`, SSH by key only, joins known Wi-Fi networks and Tailscale at boot.
- The SSH private key is NOT in this repository. To work from another machine, add that machine's public key to `~pi/.ssh/authorized_keys` and allow it in your network access policy.
- No Rust toolchain installed on the Pi yet.

## Dev machine notes
- `.cargo/config.toml` is deliberately not committed (it was a Windows long-path workaround).
- `deploy/wifi/*.ps1` read Wi-Fi profiles from the local machine; their output goes outside the repository and must stay there.
