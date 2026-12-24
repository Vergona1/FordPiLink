# carlink-vehicle

Vehicle data fusion for carlink: the car's own NMEA and status over iAP2, an
ELM327 OBD-II adapter on a USB-A port, an optional gpsd GNSS receiver, a
per-field merge with source ranking, and fuel-range estimates. It implements
`carlink_core::services::VehicleDataSource` for the two own-I/O sources.

Contract: `docs/ARCHITECTURE.md` section 5.7. Specs: `docs/spec/02-iap2.md`
§6.2-6.3 and `docs/spec/06-apps-phone.md` §1.2 and §3.4.

## Modules

| Module | Contents |
|---|---|
| `lib.rs` | `VehicleHub` (`new`, `ingest_nmea`, `ingest_iap2_status`, `ingest`, `source_lost`, `run`, `stats`), `VehicleError`, `HubStats`, `summary()` |
| `nmea` | `verify` (XOR checksum), `canonical` (the clean sentence, for gpsd), `parse` (GGA, RMC, HDT, PASCD), `utc_ms`, `days_from_civil` |
| `iap2` | `convert_status`: iAP2 `VehicleStatusUpdate` integers to samples with the configured units, plus the list of dropped values |
| `obd` | `PidTable` (data-driven, `src/data/obd_pids.toml`), `decode`, `parse_response`, `parse_supported`, `sample_for`, `Elm<T>` (ELM327 text protocol over any async stream), `ObdSource` (serial port, polling, reconnect) |
| `gpsd` | `parse_line` (TPV, SKY), `parse_iso_ms`, `GpsdSource` (TCP client, WATCH, reconnect) |
| `range` | `RangeEstimator` (learned consumption, range from fuel level), `LowRangeMonitor` (hysteresis), `needs_fuel_within` |
| `fifo` (Linux) | writes the car's NMEA into a FIFO for gpsd; non-blocking, drops on a full pipe |
| `clock` (Linux) | one-shot clock step from a fresh GNSS UTC time when the offset exceeds `clock_step_threshold_s` |

Key types: `VehicleHub` (the only type the daemon needs), `PidTable` / `PidDef`,
`Elm<T>`, `ObdSource`, `GpsdSource`, `RangeEstimator`, `RangeEstimate`,
`LowRangeMonitor`, `GpsdState`, `HubStats`.

### Data flow

```
car NMEA (iAP2 0xFFFB) ──► ingest_nmea(Iap2Location) ──► VehicleBus.apply_all ──┐
car status (iAP2 0xA101) ─► ingest_iap2_status ──────────────────────────────────┤
                                  └─(car NMEA)──► FIFO ──► gpsd                    │
OBD (ELM327) ──► ObdSource ──┐                                                     │
gpsd TCP ──────► GpsdSource ─┴─► mpsc ─► hub loop ──► VehicleBus (watch) ◄────────┘
                                      │
                    every 1 s: derived range (if the car gives none), low-range toast
```

Merge rule (in `carlink-core`): a reading replaces a stored value unless the
stored one comes from a higher-ranked source and is fresher than
`vehicle.stale_after_ms`. Ranks: iAP2 50, CarPlay info 45, OBD 40, gpsd 30,
derived 10.

## Usage

```rust
use std::sync::Arc;
use carlink_core::{Config, EventBus, VehicleBus, ShutdownHandle};
use carlink_vehicle::{VehicleHub, summary};

let cfg = Arc::new(Config::load_or_default(path)?);
let bus = VehicleBus::new(cfg.vehicle.stale_after_ms);
let events = EventBus::new(256);
let hub = VehicleHub::new(cfg.clone(), bus.clone(), events.clone());
let (handle, shutdown) = ShutdownHandle::new();
tokio::spawn(hub.clone().run(shutdown));

// iAP2 driver events:
hub.ingest_nmea(&sentence, DataSource::Iap2Location);   // Iap2Event::Nmea
hub.ingest_iap2_status(&status);                         // Iap2Event::VehicleStatus
hub.source_lost(DataSource::Iap2Location);               // iAP2 link went down: clears location and status

// assistant / status endpoint:
let json = summary(&bus.snapshot(), &cfg, Stamp::now());
```

## Configuration

Section `[vehicle]` (defaults in `carlink-core`):

| Key | Default | Meaning |
|---|---|---|
| `stale_after_ms` | 5000 | a lower-ranked source may replace a value older than this |
| `max_age_ms` | 10000 | older values are reported as `null` with their age |
| `tank_litres` | 78.7 | 4-door Bronco tank (2-door about 64 L) |
| `default_consumption_l_per_100km` | 12.4 | used until consumption is learned |
| `estimate_range` | true | publish the derived range when the car gives none |
| `low_range_km` | 80 | low-range toast below this (hysteresis +10 %) |
| `clock_step_threshold_s` | 30 | step the clock from GNSS if off by more, 0 = never |
| `iap2_range_unit` | `kilometres` | or `miles` (UNCONFIRMED on SYNC 4) |
| `iap2_temperature_divisor` | 1.0 | 10 if the car sends tenths of a degree |
| `iap2_temperature_unit` | `celsius` | or `fahrenheit`; applied after the divisor (UNCONFIRMED on SYNC 4) |
| `nmea_fifo` | `/run/carlink/nmea` | FIFO for gpsd; empty string disables |

`[vehicle.obd]`: `enabled` (false), `device` (`/dev/ttyUSB0`, a udev symlink is
advised), `baud` (38400), `protocol` (0 = automatic), `fast_interval_ms` (500, RPM
and speed), `slow_interval_ms` (5000), `timeout_ms` (1000), `extra_pids` (mode 01
PIDs to publish raw), `pause_when_engine_off` (true), `engine_off_interval_ms`
(30000, slow PIDs while the engine is off, never faster than `slow_interval_ms`; 0 =
not at all), `trace` (false).

`[vehicle.gpsd]`: `enabled` (false), `addr` (`127.0.0.1:2947`), `reconnect_s` (5).

`[general] units` changes the summary units (`imperial` gives mph, miles, °F,
gal/h). `[safety] moving_threshold_mps` sets the moving threshold for `motion`.

## Sources and research notes

Mode 01 formulas (verified against the SAE J1979 table as published on
en.wikipedia.org/wiki/OBD-II_PIDs, checked 2026-12-23):

| PID | Name | Formula | Note |
|---|---|---|---|
| 0x0C | engine speed | (256A+B)/4 rpm | |
| 0x0D | vehicle speed | A km/h | |
| 0x2F | fuel tank level | 100/255 * A % | |
| 0x05 | coolant temp | A-40 °C | |
| 0x46 | ambient air temp | A-40 °C | |
| 0x0F | intake air temp | A-40 °C | |
| 0x42 | control module voltage | (256A+B)/1000 V | |
| 0x5E | engine fuel rate | (256A+B)/20 L/h | |
| 0xA6 | odometer | (A*2^24+B*2^16+C*2^8+D)/10 km | support varies by vehicle |
| 0x33 | barometric pressure | A kPa | |
| 0x04 / 0x11 | engine load / throttle | 100/255 * A % | |
| 0x5C | engine oil temp | A-40 °C | published as extra |
| 0x31 | distance since codes cleared | 256A+B km | published as extra |

Ford mode 0x22 DIDs (fuel level, tyre pressures, transmission temperature, gear):
**not added.** Searches on 2026-12-23 found only generic statements that Ford's
mode 22 DIDs are undocumented publicly (for example
https://www.ford-trucks.com/forums/1579756-extended-can-pid-codes-mode-22-obd2.html
and https://www.f150forum.com/f2/extended-can-pid-codes-mode-22-obd2-444518/, where
the thread had no replies with codes). No DID was copied from any source. The code
path supports them (`mode = 0x22`, 2-byte DID, `header = "7E0"` for `ATSH`), so
verified entries can be appended to `obd_pids.toml` after capture in the truck.

gpsd: https://gpsd.gitlab.io/gpsd/gpsd_json.html (TPV, SKY; fix when mode >= 2, a
time is present, and the report is not stale by the monotonic clock).

NMEA checksum and sentence layouts: `docs/spec/02-iap2.md` §6.2 (the three sample
sentences in that section verify with the printed checksums; a unit test checks
them).

Not used: the orangecar and catplay references are not consulted, per the project
rules.

## Assumptions to verify in the truck

1. SYNC 4 sends `$GPGGA`, `$GPRMC`, `$PASCD` (and maybe `$GPHDT`) on `0xFFFB` at about 1 Hz (spec 02 §6.2, UNCONFIRMED). The first contact of each sentence type is logged at info level with the raw text.
2. `$PASCD` layout: gear at field 3 (`D`, constant `PASCD_GEAR_FIELD`); field 5 is a sample count N, followed by N (time offset, speed in m/s) pairs, so the newest speed is at field `5 + 2N`. N is clamped to 1..=50; when that field is missing or unreadable the fixed field 7 (`PASCD_SPEED_FIELD`) is used. Field 4 is not interpreted.
3. `0xA101` range (param 3) unit is km, temperatures are whole degrees C (UNCONFIRMED). The raw integers of params 3 to 6 are logged at info on first contact, together with the configured units, and for the first 8 changes; a parameter that appears for the first time later is logged at info too. A value that is dropped (sentinel or implausible) is logged at warn once per field and reason with its raw integer, then at debug. If the logged numbers do not match the dashboard, set `iap2_range_unit`, `iap2_temperature_divisor` or `iap2_temperature_unit`. If the car sends `range_gasoline` (param 9) instead of param 3, that is used as a fallback (2 bytes, big-endian, in `iap2_range_unit`).
4. Unmapped status parameters are logged on first contact with their length and first 32 bytes as hex; the car's units can be read from that log. A parameter that changes is logged at info for its first 8 changes, then at debug. At most 64 ids are tracked.
5. ELM327 adapter: default `ATSP0` finds the protocol; the Bronco's PCM answers mode 01 through the functional header `7DF` (11-bit CAN, ELM protocol 6). Not confirmed; the adapter's reply log (`trace = true`) shows what it says. After the supported-PID probe the adapter is asked for the protocol in use (`ATDPN`, logged at info). Table entries with a custom `header` are only polled on CAN: the functional header put back afterwards is `7DF` for protocols 6/8 and `18DB33F1` for 7/9. On any other protocol (or an unreadable `ATDPN` reply) those entries are skipped and named in one warning. An `ATSH` that is not answered with `OK` ends the session.
6. The Bronco answers PID 0x2F (fuel tank level) to a plain mode 01 request. Unverified. Without it no OBD range is derived; the car's iAP2 range (if sent) is used instead.
7. Pausing: RPM is the engine-state signal. The engine counts as off only after about 60 s of continuous zero or missing RPM (`60000 / fast_interval_ms` consecutive readings, at least 3), so an auto start-stop halt at a light does not pause anything. With `pause_when_engine_off` the adapter is then polled for RPM every 2 s, slow PIDs every `max(slow_interval_ms, engine_off_interval_ms)` (30 s by default, not at all when `engine_off_interval_ms` is 0), and the other fast PIDs not at all; one positive RPM reading makes every PID due at once. Values older than `max_age_ms` (10 s) read `null` in `summary()`, so battery voltage and temperatures from OBD are `null` for part of each 30 s. The fuel level is the exception: the last reading is repeated with each RPM probe, with a fresh stamp, for up to 60 s after it was read, so the level and the derived range stay available while parked (the reported `age_ms` is then the age of the repeat, not of the reading). Whether the Bronco's PCM keeps answering RPM as 0 (rather than NO DATA) during a start-stop halt is not known; both are handled the same way. While no session gets the adapter ready (ignition off, `UNABLE TO CONNECT`), the port is reopened after 5, 10, then every 15 s.
8. `0xA6` odometer and `0x31` are optional and may return NO DATA.
9. gpsd fixes do not depend on the local wall clock (the Pi has no RTC, so it is wrong at boot and may stay wrong without NTP). Stale reports are detected with the monotonic clock: each connection remembers GNSS time minus monotonic time from its first valid TPV, a newer TPV moves that offset forward, and a TPV that lags it by more than 3 s (a buffered or replayed report) is dropped whole, including its time. If every TPV lags for 10 s (the receiver corrected its time backwards, or the first report had a bad time), the offset is taken anew. The GNSS time of each accepted TPV is published first, so the hub can step the clock from it.
10. Clock step: needs `CAP_SYS_TIME`; happens at most once per process. The GNSS date is untrusted: it must be 2025 or later (less than 30 years on), it is taken with its age added, the clock only moves forward, and two consecutive readings (not one reading seen on two ticks) must agree on the offset within 2 s. A clock ahead of GNSS is left alone and logged once. The decision is in `clock::StepGate`.
11. NMEA FIFO: gpsd must be started with `/run/carlink/nmea` as a device. The writer creates the FIFO if missing (needs `/run/carlink` writable), with mode 0664 set by `chmod`, so the umask does not matter. An existing path that is not a FIFO is refused, and the feed stops if it is replaced by a non-FIFO. gpsd's user needs read access to the FIFO (for example, group `carlink` with the group added to gpsd's user). The systemd unit for carlinkd should set `RuntimeDirectory=carlink` so `/run/carlink` exists and is owned by the service.
12. OBD-II: the supported-PID bitmaps of all ECUs that answer `0100`, `0120`, ... are merged, so a second ECU with a small bitmap does not hide the PCM's PIDs. Table PIDs the ECU does not list are logged at info. Replies use the first line that decodes; ISO-TP multi-frame replies are joined. The adapter must identify as ELM327 or STN after `ATZ` (`ATI`). Five replies in a row for other PIDs restart the session.
13. Car status (iAP2 0xA101) is re-applied with a fresh stamp each second while the iAP2 link is up, and cleared when the link is lost. Values the car sends on change (range, temperatures) therefore do not age out after 10 s. Sentinel values (range `0xFFFF`, temperature `0x7FFF`) and implausible ones (range above 3000 km, temperature outside -60..85 °C after conversion) are dropped, and the value kept from an earlier update is then no longer refreshed. Unmapped parameters of 1, 2 or 4 bytes with an id of 0..=63 (the schema ends at 30) are published as `iap2_status_<id>` extras; larger ids appear only in the first-contact log. At most 64 such extras are kept and re-applied.
14. RMC: its position, course and speed are used, but each is dropped while a GGA fix, an HDT heading or a PASCD speed (wheel speed) was seen within 3 s, so GGA, HDT and PASCD keep priority and the values do not alternate. This assumes the PASCD speed is the better one; if the truck shows otherwise, the preference is in `VehicleHub::prefer_gga_and_hdt`. An RMC speed above 120 m/s is dropped with its course, and an HDT heading outside 0..=360 is dropped.
15. Derived range: when no real source (iAP2, OBD extra, mock) reports a fresh range, the estimate from the fuel level is published every second with a fresh stamp (source `derived`). A fresh range from the car always wins.

## Testing

`cargo test -p carlink-vehicle` runs 143 unit tests on Windows, platform neutral
except one that is left out on Linux because it would step the clock there. On Linux three more run, for the FIFO (`fifo.rs`); so far they have only
been compiled for `aarch64-unknown-linux-gnu`, not executed. The OBD tests use a
fake ELM327 over an in-memory duplex stream, including the whole poll loop under
paused time; the gpsd test uses a fake TCP server.

What still needs testing on the truck or the Pi:

* the serial open and the ELM327 init on a real adapter (baud, protocol, `ATZ` timing);
* which PIDs the Bronco answers (log `supported`); odometer and fuel level in particular;
* real NMEA from the car (checksums, `PASCD` fields, rate);
* gpsd against a real USB receiver, and the clock interplay with chrony;
* the FIFO with a real gpsd reader (open/ENXIO path, reader restart);
* clock stepping with and without `CAP_SYS_TIME`;
* range learning against a real fuel-rate PID (0x5E) and a plausible consumption.

## Features not compiled or run here

* `tokio-serial` opens the device with its default (non-libudev) backend; device enumeration by udev is not used. It compiles for both Windows and aarch64; the serial open path itself has not been run.
* The Linux part of `fifo.rs` and the `clock_settime` call in `clock.rs` compile for
  `aarch64-unknown-linux-gnu` and have not been run. `cargo test -p carlink-vehicle` on
  the Pi runs the FIFO tests; the clock call has no test, because it would change the
  system clock (the decision before it is tested everywhere).
* No C dependencies; `libudev` is off.

## REQUESTS

`carlink-core`: none open (`vehicle.iap2_temperature_unit` and
`vehicle.obd.engine_off_interval_ms` exist and are used).

`carlinkd` has to wire:

* `VehicleHub::new` and `run`, as under Usage;
* `Iap2Event::Nmea` to `ingest_nmea(.., DataSource::Iap2Location)` and
  `Iap2Event::VehicleStatus` to `ingest_iap2_status`;
* one `source_lost(DataSource::Iap2Location)` each time the iAP2 link ends, also
  before a USB re-attach.
