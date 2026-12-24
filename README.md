# FordPiLink

A Raspberry Pi 5 device, written in Rust, that presents itself to a Ford SYNC 4 head unit as an iPhone using CarPlay, with its own apps and voice assistant.

**Work in progress. It runs on a Raspberry Pi 5 with a simulated car. A CarPlay session in the truck is not confirmed yet.** See [HANDOFF.md](HANDOFF.md).

| Path | Contents |
|---|---|
| `crates/` | Rust workspace |
| `docs/ARCHITECTURE.md` | Design and crate contracts |
| `docs/design/` | Style guide of the car screen |
| `docs/spec/` | Research notes per subsystem |
| `deploy/` | Installer, services, USB overlay, SD card and Wi-Fi setup scripts |
| `android/` | Location helper for the Android apps |

This is an unofficial hobby project, not affiliated with or endorsed by Apple or Ford.
