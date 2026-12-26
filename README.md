# FordPiLink

A Raspberry Pi 5 device, written in Rust, that presents itself to a Ford SYNC 4 head unit as an iPhone using CarPlay, with its own apps and voice assistant.

**Work in progress. It runs on a Raspberry Pi 5 with a simulated car. A CarPlay session in the truck is not confirmed yet.** See [HANDOFF.md](HANDOFF.md).

| Path | Contents |
|---|---|
| `crates/` | Rust workspace |
| `docs/ARCHITECTURE.md` | Design and crate contracts |
| `docs/STARLINK.md` | The Starlink app |
| `docs/design/` | Style guide of the car screen |
| `docs/spec/` | Research notes per subsystem |
| `deploy/` | Installer, services, USB overlay, SD card and Wi-Fi setup scripts |
| `android/` | Location helper for the Android apps |

## What it does

- **Apps**: Waze, Google Maps and Spotify run in Android, beside a fixed side bar. Android can start together with the Pi. When an app has to wait for it, the screen says so and the app opens by itself.
- **Phone**: calls, and from the iPhone its contacts, favorites and recent calls. On the iPhone open Settings > Bluetooth, tap (i) next to the car's name and turn on Sync Contacts, Phone Favorites and Phone Recents. Favorites and recent calls are never written to the card.
- **Starlink**: how the dish is doing, read from the dish itself, and the Starlink account website, where the owner signs in. The numbers of the dish are not checked with a real one yet. See [docs/STARLINK.md](docs/STARLINK.md).
- **Assistant**: operates the apps and the phone by voice.

Install `carlinkd`, `carlink-shell` and `/usr/libexec/carlink-intent` together, from the same version.

**What FordPiLink changes in Android.** At each start `carlinkd` empties the status bar, switches off the banners of notifications (heads-up, for all apps) and takes the right to picture in picture from Google Maps and Waze, whose small floating map covered other apps. The notifications themselves still arrive, and YouTube and all other apps keep their picture in picture. `quiet_apps = false` under `[apps.waydroid]` brings back what was set in Android before, at the next restart of `carlinkd`. `deploy/waydroid-setup.sh configure` also switches off the opening film of Android, so that apps open about 8 s sooner after power-on (expected, not measured yet); `--boot-film` keeps it.

**Reading Waze's next turn is off by default** (`nav.control.turns = false`). When switched on, a helper app inside Android reads the notifications of Waze and Google Maps, and Waze's turn panel while Waze is in front, to show the next turn in the side bar, also beside other apps, and on the home screen, while the map is not in front. This probably conflicts with Waze's terms, which forbid automated access to its content. Whoever switches it on decides that for themselves.

This is an unofficial hobby project, not affiliated with or endorsed by Apple or Ford.
