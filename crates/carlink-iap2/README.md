# carlink-iap2

Phone-role iAP2 session for the carlink daemon. The Raspberry Pi acts as the
iPhone toward the car over the USB link. The crate covers link framing and
sequencing, the control session, identification, car authentication, the
post-authentication burst, and typed events for car data.

The protocol code is platform neutral and sans-IO. Only `run`,
`run_with_tunables` and `testing::FakeCar::{run, drive}` touch tokio, and they
do no protocol work themselves. `run` also reads and writes the two files of
`[iap2]` (see "Files").

## Usage

```rust,ignore
use carlink_iap2::{Iap2Command, Iap2Event, run};

let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
let (commands_tx, commands_rx) = tokio::sync::mpsc::channel(16);

let reason = run(iap2_config, byte_pipe, events_tx, commands_rx, shutdown).await?;
```

`run` takes everything from the configuration. `run_with_tunables(cfg,
tunables, ...)` takes explicit values for the UNCONFIRMED switches instead.

Events the daemon should handle:

- `LinkUp { max_payload }`: the link is open.
- `Identified(Box<CarIdentification>)`: the car's self-description. Logged raw
  on first contact. `to_car_info()` gives a `CarInfo`.
- `Ready { used_strategy }`: bring-up finished. The driver remembers
  `used_strategy`; the daemon has nothing to store.
- `CarPlayStart(CarPlayStartHint)`: the car asked for CarPlay (0x4301).
- `Nmea(String)`: checksum-verified location sentence. May be dropped when
  the consumer is behind.
- `VehicleStatus(Iap2VehicleStatus)`: range, temperatures and status fields.
  May be dropped when the consumer is behind.
- `PowerOffered { max_current_ma }`, `LinkRestarted`.
- `CallControl(CarCallCommand)`: 0x415A..=0x4161, every time it arrives. The
  number of a `Dial` has only digits, `+`, `*`, `#` and `,`; other
  destinations (a FaceTime address) are reported as `Unhandled`.
- `Seek(SeekTo)`: 0x5003 with an elapsed time, always `Absolute`.
- `Hid(CarHidMessage)`: 0x6800, 0x6802 and 0x6803, the raw descriptor and
  reports. Decoding is up to `carlink-airplay`.
- `RouteGuidance { wanted }`: the car's own displays want the next turns
  (0x5200), or no longer (0x5203). Only with `guidance` or `guidance_demo`;
  with both off 0x5200 is reported as `Unhandled`.
- `Unhandled { id, payload }`: a message this crate does not act on, or one of
  the three kinds above that could not be decoded. Once per id and session.
  `payload` is the whole encoded message; decode it with
  `csm::Message::decode`.
- `Down(LinkDownReason)`: the last event, sent exactly once, with the reason
  `run` returns. After `RejectionNotHonoured` (the car ignored our
  IdentificationRejected) the next `run` starts with `Modern`.

The driver never waits without bound on its peers. A consumer that does not
take a non-telemetry event within 1 s, or a transport that does not take a
block within 5 s, ends the run (`Shutdown` and `TransportClosed`). Shutdown is
honoured while waiting on either, and the final `Down` is given 1 s.

Commands accepted: `NowPlaying`, `Calls`, `CarPlayAvailability { wired }`,
`RouteGuidance(Option<Guidance>)`, `RequestStop`. Now-playing updates are rate
limited to one per 500 ms.

`CarPlayAvailability` is the only command that reports a refusal. Once the
session is Ready and the car does not list 0x4300, the call returns
`Iap2Error::Gated(0x4300)`. Before Ready the request is kept and sent with the
burst. Other messages the car does not list are logged once and dropped.
`Iap2Error::Busy` means the send queue (64 packets) is full.

### Turns

`RouteGuidance(Some(route))` gives the next turns to the displays the car asked
for: at most once a second, and only what changed (spec 02 §6.9). It may be sent
before the car asks. Send it again at least every 3 s, also when nothing
changed: after 8 s without it the car is told that there is no route.
`Guidance::counted_down` says what may still be shown of an old reading.
`RouteGuidance(None)` clears the displays at once.

A direction that is not certain is `TurnKind::Unknown`. "Keep left" and "keep
right" have no kind, because the spec has no name for their codes: they are
`Unknown` too.

Both switches are off by default. The command is then ignored and nothing new
goes to the car.

- `guidance`: turns are sent, and 0x5200 without a route is answered with "no
  route". Nothing in this project reads real turns yet.
- `guidance_demo`: `carlinkd` shows a made-up route of 60 s, once for each link,
  from when the car asks and stands still: straight, left, right, the second
  exit of a roundabout, arrival. Every name begins with "TEST". It ends at the
  first movement, or when the speed is no longer known. Plug the cable in again
  to repeat it.

### Re-attach

A car that leaves the bus and comes back gets a new `BytePipe`
(`HostReattach`). The old `run` returns `TransportClosed`; call `run` again
with the same configuration and the new pipe. The device UUID and the start
strategy stay the same because both are stored.

A car that starts its link again on the same pipe is also served: a SYN on an
open link restarts it, with the same first PSN too once data has flowed, and
the event is `LinkRestarted` followed by a complete new bring-up. A packet that
was cut off by the car leaving is dropped when a transfer starts with the
detect sequence or a valid SYN.

When driving `Iap2Session` directly, call `handle_bytes` or `handle_timeout`
with the current time before `send`: `send` and `poll_transmit` take no time
and use the time of the last such call. `run` does this for every command.

## Configuration

From `carlink_core::config::Iap2Config`:

| Key | Use |
| --- | --- |
| `start_strategy` | `RejectStartSession` (default) or `Modern` (0x4300/0x4301 path). |
| `persist_strategy`, `strategy_path` | Remember the strategy that worked (see "Files"). |
| `device_uuid`, `device_uuid_path` | Device UUID, or the file of the generated one (see "Files"). |
| `tz_offset_minutes`, `dst_offset_minutes` | Offsets of DeviceTimeUpdate. |
| `device_name` | Name sent in 0x4E09. |
| `request_location`, `location_sentences` | Ask for NMEA and filter sentences. |
| `request_vehicle_status` | Ask for vehicle status (0xA100). Requests the ids the car declares in component 21 (3..=6 and 9..=20). |
| `fake_battery_percent`, `power_max_current_ma` | Power answers. |
| `initial_retransmit_ms`, `max_negotiation_rounds` | Link tuning. |
| `link_open_deadline_ms`, `identification_deadline_ms`, `authentication_deadline_ms` | Bring-up deadlines. |
| `link.max_outstanding`, `link.max_packet_len` | Send-side caps. |
| `guidance`, `guidance_demo` | The next turns on the car's own displays (see "Turns"). Off. |
| `trace_packets`, `trace_messages` | Packet (with hex dump) and message tracing. |

The remaining keys are the switches under "Tunables".

### Files

- `strategy_path` holds, for example,
  `{"strategy":"modern","configured":"reject_start_session"}`. It is written on
  `Ready` and, with `modern`, after `RejectionNotHonoured`, before `Down` is
  delivered. `configured` is the value of `start_strategy` at that time. When
  the owner changes `start_strategy`, the record no longer counts. Deleting the
  file or `persist_strategy = false` returns to the configured strategy. A car
  that does not list 0x4301 is recorded as `reject_start_session` even with
  `start_strategy = "modern"`; set `persist_strategy = false` to pin `modern`.
- `device_uuid_path` holds the generated UUID. It is written once; a damaged
  file is replaced.

A file that cannot be read or written costs a warning, never the link. A UUID
that cannot be stored is not used: the session then derives one from the device
name, which is also what `Iap2Session` does without the driver.

## Tunables

`SessionTunables` holds the values spec 02 marks UNCONFIRMED for SYNC 4.
`SessionTunables::from_config` takes each one from the `[iap2]` key of the same
name (`ack_session` from `ack_session_mode`).

| Field | Default | Meaning |
| --- | --- | --- |
| `send_gate` | `true` | Refuse messages the car did not list (spec 02 §4.3). |
| `auth_first` | `false` | Authenticate (0xAA00..0xAA05) before identification (§4.1). |
| `advertised_window` | `0x7F` | Receive window in the SYN+ACK (§12 item 5). |
| `advertised_max_len` | `0xFFFF` | Receive limit in the SYN+ACK (§12 item 5). |
| `ack_session` | `Zero` | Session id of ACK-only packets: `Zero` or `AckedSession` (§12 item 6). |
| `echo_detect_when_open` | `true` | Echo the car's detect sequence while open (§2.1). |
| `eak_without_unacked_is_fatal` | `true` | An EAK asking for packets we no longer hold ends the link (§2.8); off answers with a plain ACK. |
| `send_time_update` | `false` | Send DeviceTimeUpdate (§4.6, item 7). The driver takes the system clock when it is later than 2024-01-01. |
| `tz_offset_minutes`, `dst_offset_minutes` | `0` | Offsets in DeviceTimeUpdate. |
| `usb_transport_identifier`, `bluetooth_address` | unset | Transport identifiers (§4.6). Spec 02 infers that the USB one equals the gadget's serial number. |
| `device_uuid` | unset | UUID to announce, sent in the upper-case 8-4-4-4-12 form. Unset: the stored one. |
| `challenge_ladder_rsa` | `[20, 32, 16]` | Challenge lengths for certificates other than 607..=609 bytes (§4.5). |

## Testing

`cargo test -p carlink-iap2` runs the unit tests, which include the spec test
vectors, plus the fake car harness in `testing.rs`. The fake car drives the
phone through detect, SYN, final ACK, identification, authentication and
subscriptions, for both start strategies, with and without the send gate, with
authentication first, and through a re-attach on a new and on the same pipe.

`testing` is part of every build, for `carlinkd --simulate`:

```rust,ignore
let (phone_end, car_end) = BytePipe::pair(BYTE_PIPE_DEPTH);
let car = FakeCar::new(FakeCarOptions { offer_carplay_start: true, ..Default::default() });
tokio::spawn(car.run(car_end, Some(Duration::from_secs(1))));
let reason = carlink_iap2::run(cfg, phone_end, events, commands, shutdown).await?;
```

`run` connects, answers every block and repeats the location and vehicle status
samples at the given interval until the phone closes the pipe. `connect`,
`handle_bytes`, `send`, `telemetry` and `take_output` do the same steps by hand.
Dropping the future of `drive` is the car leaving the bus; the same `FakeCar`
can then be driven on a new pipe. The fake car does not lose, reorder or
retransmit packets.

## Needs truck testing

These come from spec text and Ford-specific behaviour the spec leaves open.
Each one is a tunable or a first-contact log if the car disagrees:

- Identification order: identification before authentication by default;
  `auth_first` switches it.
- Certificate length 908 bytes: a 20-byte challenge is sent first, then 32,
  then 16 (`challenge_ladder_rsa`). A 607..=609-byte certificate gets 32 first.
- Receive window advertised as 0x7F with 0xFFFF maximum length
  (`advertised_window`, `advertised_max_len`).
- ACK-only packets use session 0 (`ack_session`).
- Immediate ACK policy and EAK semantics (retransmit all unacknowledged). The
  EAK payload is logged on first contact. An EAK with nothing unacknowledged
  after its PAN ends the link (`eak_without_unacked_is_fatal`).
- Idle timeout: `retransmit timeout x (max retransmissions + 1)` with no packet
  from the car while data is unacknowledged, counted from the later of the
  car's last packet and the first transmission of the oldest unacknowledged
  packet. A car that is quiet while we have nothing to send is never idle.
- A packet longer than the advertised receive limit ends the link with
  `OversizedPacket`. With the default limit 0xFFFF this cannot happen.
- RST and SLP handling, and 0xA0 treated as reset. Sleep is the exact control
  byte 0x08; 0x48 is data.
- Final ACK PSN and first data PSN. The first data packet may follow the final
  ACK's PSN + 1 once; logged.
- Detect is not originated by the phone; the car's detect echo is answered
  (`echo_detect_when_open`).
- Legacy vs modern start: the car may send 0x4301 even when not listed.
  An ignored rejection is reported as `RejectionNotHonoured`.
- DeviceTimeUpdate (0x4E0B) is off by default (`send_time_update`).
- DeviceTransportIdentifier (0x4E0E) is sent only when the transport
  identifiers are set.
- Send gate: on by default; a car that rejects unlisted messages keeps the
  gate on.
- Whether SYNC 4 uses call control (0x415A..=0x4161), 0x5003 or HID over iAP2
  at all during CarPlay. The elapsed time of 0x5003 is taken as milliseconds,
  like the field we report; the spec gives no unit.
- A SYN on an open wired link (restart, §2.10), with a new or the same PSN.
- Call UUID in 0x4155 is a random version-4 UUID per call, upper case.
- Power: after an answered 0xAE00, a 0xAE03 sends nothing more; 0xAE02 lets a
  later 0xAE00 be answered again.
- Turns (`guidance_demo`, parked): what each display draws for each kind of
  turn, whether it takes the order, the pace and the texts, and whether lengths
  count bytes. A wrong arrow or a disturbed link: switch it off.
- Vehicle status units are unconfirmed; the integers are passed through.

## Not implemented

- File transfer (artwork), external accessory, lanes (0x5204) and iAP1.
- Signal strength, registration and carrier in CommunicationsUpdate are fixed
  values: `Iap2Command` carries no phone indicators. The call count (field 10)
  follows `Iap2Command::CallState` and is 0 or 1.
- One call at a time in CallStateUpdate: a waiting call is not reported to the
  car.
- We do not announce "set elapsed time available" (now playing field 13), so a
  car that looks at it may not offer seeking.

## REQUESTS

Changes needed in other crates. This crate does not edit them.

- `carlinkd`: handle `CallControl`, `Seek` and `Hid` as in
  `docs/ARCHITECTURE.md` section 6, call `run` again for each `HostReattach`,
  and use `testing::FakeCar::run` for `--simulate`. It must not store the start
  strategy itself.
- `docs/ARCHITECTURE.md` section 5.1 has `used_strategy` written on every
  `Ready`. When the car does not list 0x4301 no choice was made, so the write
  replaces `modern` for no reason. Storing nothing in that case would be better.
- `docs/ARCHITECTURE.md` section 5.10 describes pumping the fake car by hand;
  `FakeCar::run` does it.
