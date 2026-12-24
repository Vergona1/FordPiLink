# Handoff (2026-12-24)

## Goal
- A Pi 5 (8 GB) stays in a 2022 Ford Bronco Wildtrak. The car sees it as an iPhone over one USB cable that also powers it.
- iPhone pairs to the Pi over Bluetooth for calls. The Pi uses the car's Starlink Wi-Fi.
- Waze / Google Maps (Waydroid), Spotify, YouTube. A passenger types while driving.
- The Sync voice button opens our own assistant: speech to `gpt-live-transcribe`, tool calls and web search by `gpt-6-luna`, spoken reply. The owner supplies the API key on the device.
- Car data is read for the assistant, fuel routing and location.
- Everything in Rust, low RAM use (the Android location helper is the one exception).
- CarPlay device name, Bluetooth name and UI title should be "FordPiLink".

## Status
- All crates are written, `carlinkd` included. Tests pass on Windows and `cargo check --workspace --target aarch64-unknown-linux-gnu` succeeds.
- `carlinkd --simulate-for 12` runs the whole daemon against a made-up car and exits with 0 when the session was complete.
- The audit findings in [docs/AUDIT-FINDINGS.md](docs/AUDIT-FINDINGS.md) were worked through. The independent review of `carlink-assistant` was cut short and is still open.
- The installer, systemd units, Waydroid setup and the Android location helper are in `deploy/` and `android/`.
- The design of [docs/design/STYLEGUIDE.md](docs/design/STYLEGUIDE.md) is in the shell. The fast start is part of `deploy/install.sh`; `sudo fordpilink boot` shows how long the last start took.
- First run on the Pi 5 (2026-12-24): USB role switch, simulated drives, YouTube and Waydroid work there.
- In the truck the Pi did not become USB host at the CarPlay role switch: the kernel's role knob does nothing while the car powers the port. The host mode is now forced ([docs/spec/01-usb-gadget.md](docs/spec/01-usb-gadget.md)). This has not been tried on the truck yet, and no CarPlay session in the truck is confirmed.

## Next steps
1. Work through the findings of the whole-system review.
2. Install the current version on the Pi ([deploy/README.md](deploy/README.md)).
3. Try the forced host mode in the truck: `sudo fordpilink probe --switch` shows whether the Pi becomes USB host and survives the role switch. The truck may cut power at that moment, which would need a battery hold-up or a second power feed.

## Device state
- Raspberry Pi OS (Debian 13 trixie), updated 2026-12-23, user `pi`, SSH by key only, joins known Wi-Fi networks and Tailscale at boot.
- The SSH private key is NOT in this repository. To work from another machine, add that machine's public key to `~pi/.ssh/authorized_keys` and allow it in your network access policy.
- FordPiLink has run on it. The installer sets up Rust when it is missing.

## Dev machine notes
- `.cargo/config.toml` is deliberately not committed (it was a Windows long-path workaround).
- `deploy/wifi/*.ps1` read Wi-Fi profiles from the local machine; their output goes outside the repository and must stay there.
