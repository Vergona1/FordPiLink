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

**Reading Waze's next turn is off by default** (`nav.control.turns = false`). When switched on, a helper app inside Android reads the notifications of Waze and Google Maps, and Waze's turn panel while Waze is in front, to show the next turn in the side bar, also beside other apps, and on the home screen, while the map is not in front. This probably conflicts with Waze's terms, which forbid automated access to its content. Whoever switches it on decides that for themselves.

This is an unofficial hobby project, not affiliated with or endorsed by Apple or Ford.
