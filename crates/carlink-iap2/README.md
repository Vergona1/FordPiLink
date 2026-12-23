# carlink-iap2

Phone-role iAP2 session for the carlink daemon. The Raspberry Pi acts as the
iPhone toward the car over the USB link. The crate covers link framing and
sequencing, the control session, identification, car authentication, the
post-authentication burst, and typed events for car data.

The protocol code is platform neutral and sans-IO. Only `driver::run` and
`driver::run_with_tunables` touch tokio, and they do no protocol work
themselves.

## Usage

```rust,ignore
use carlink_iap2::{Iap2Command, Iap2Event, run};

let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
let (commands_tx, commands_rx) = tokio::sync::mpsc::channel(16);

let reason = run(iap2_config, byte_pipe, events_tx, commands_rx, shutdown).await?;
```

`run_with_tunables(cfg, tunables, ...)` takes explicit values for the
UNCONFIRMED switches (see "Tunables" below). `run` uses the spec defaults.

Events the daemon should handle:

- `LinkUp { max_payload }`: the link is open.
- `Identified(Box<CarIdentification>)`: the car's self-description. Logged raw
  on first contact. `to_car_info()` gives a `CarInfo`.
- `Ready { used_strategy }`: bring-up finished. Persist `used_strategy` so
  the next start can use the path that worked.
- `CarPlayStart(CarPlayStartHint)`: the car asked for CarPlay (0x4301).
- `Nmea(String)`: checksum-verified location sentence. May be dropped when
  the consumer is behind.
- `VehicleStatus(Iap2VehicleStatus)`: range, temperatures and status fields.
  May be dropped when the consumer is behind.
- `PowerOffered { max_current_ma }`, `LinkRestarted`.
- `Unhandled { id, payload }`: a message this crate does not act on. Action
  messages from the car arrive every time, so the daemon can act on each:
  call control 0x415A..=0x4161 (InitiateCall, AcceptCall, EndCall, SwapCalls,
  MergeCalls, HoldStatusUpdate, MuteStatusUpdate, SendDTMF), 0x5003 (seek and
  queue), HID 0x6800/0x6802/0x6803 and USB host mode 0x7E00/0x7E02. `payload`
  is the whole encoded message; decode it with `csm::Message::decode`. Any
  other id is reported once per session.
- `Down(LinkDownReason)`: the last event, sent exactly once, with the reason
  `run` returns. `RejectionNotHonoured` means the car ignored our
  IdentificationRejected; the daemon should persist `Modern` as the start
  strategy for the next attempt on this car.

The driver never waits without bound on its peers. A consumer that does not
take a non-telemetry event within 1 s, or a transport that does not take a
block within 5 s, ends the run (`Shutdown` and `TransportClosed`). Shutdown is
honoured while waiting on either, and the final `Down` is given 1 s.

Commands accepted: `NowPlaying`, `CallState`, `CarPlayAvailability { wired }`,
`RequestStop`. Now-playing updates are rate limited to one per 500 ms.

`CarPlayAvailability` is the only command that reports a refusal. Once the
session is Ready and the car does not list 0x4300, the call returns
`Iap2Error::Gated(0x4300)`. Before Ready the request is kept and sent with the
burst. Other messages the car does not list are logged once and dropped.
`Iap2Error::Busy` means the send queue (64 packets) is full.

When driving `Iap2Session` directly, call `handle_bytes` or `handle_timeout`
with the current time before `send`: `send` and `poll_transmit` take no time
and use the time of the last such call. `run` does this for every command.

## Configuration

From `carlink_core::config::Iap2Config`:

| Key | Use |
| --- | --- |
| `start_strategy` | `RejectStartSession` (default) or `Modern` (0x4300/0x4301 path). |
| `persist_strategy`, `strategy_path` | Remember the strategy that worked. |
| `device_name` | Name sent in 0x4E09. |
| `request_location`, `location_sentences` | Ask for NMEA and filter sentences. |
| `request_vehicle_status` | Ask for vehicle status (0xA100). Requests the ids the car declares in component 21 (3..=6 and 9..=20). |
| `fake_battery_percent`, `power_max_current_ma` | Power answers. |
| `initial_retransmit_ms`, `max_negotiation_rounds` | Link tuning. |
| `link_open_deadline_ms`, `identification_deadline_ms`, `authentication_deadline_ms` | Bring-up deadlines. |
| `link.max_outstanding`, `link.max_packet_len` | Send-side caps. |
| `trace_packets`, `trace_messages` | Packet (with hex dump) and message tracing. |

## Tunables

`SessionTunables` holds the values spec 02 marks UNCONFIRMED for SYNC 4. Its
`Default` is the spec default. `SessionTunables::from_config` is the one place
that maps `[iap2]` to these values; until `carlink-core` carries the fields,
it returns the defaults.

| Field | Default | Meaning |
| --- | --- | --- |
| `send_gate` | `true` | Refuse messages the car did not list (spec 02 §4.3). |
| `auth_first` | `false` | Authenticate (0xAA00..0xAA05) before identification (§4.1). |
| `advertised_window` | `0x7F` | Receive window in the SYN+ACK (§12 item 5). |
| `advertised_max_len` | `0xFFFF` | Receive limit in the SYN+ACK (§12 item 5). |
| `ack_session` | `Zero` | Session id of ACK-only packets: `Zero` or `AckedSession` (§12 item 6). |
| `echo_detect_when_open` | `true` | Echo the car's detect sequence while open (§2.1). |
| `eak_without_unacked_is_fatal` | `true` | An EAK asking for packets we no longer hold ends the link (§2.8); off answers with a plain ACK. |
| `send_time_update` | `false` | Send DeviceTimeUpdate (§4.6, item 7). `run_with_tunables` takes the system clock (UTC, zero zone and DST offsets) when it is later than 2024-01-01. |
| `usb_transport_identifier`, `bluetooth_address` | unset | Transport identifiers (§4.6). |
| `device_uuid` | generated per session | Announce a stored UUID (§4.6 says generate once, persist). |
| `challenge_ladder_rsa` | `[20, 32, 16]` | Challenge lengths for certificates other than 607..=609 bytes (§4.5). |

## Testing

`cargo test -p carlink-iap2` runs the unit tests, which include the spec test
vectors, plus the fake car harness in `testing.rs`. The fake car drives the
phone through detect, SYN, final ACK, identification, authentication and
subscriptions, for both start strategies, with and without the send gate and
with authentication first.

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
- DeviceTimeUpdate (0x4E0B) is off by default (`send_time_update`). When on
  it carries UTC with zero zone and DST offsets until the configuration has
  them.
- DeviceTransportIdentifier (0x4E0E) is sent only when the transport
  identifiers are set.
- Device UUID: generated per session unless `device_uuid` is set.
- Send gate: on by default; a car that rejects unlisted messages keeps the
  gate on.
- Call control (0x415A..=0x4161), 0x5003 seek, HID and USB host messages are
  reported as `Unhandled` every time; the daemon has to decode and act.
- Call UUID in 0x4155 is a random version-4 UUID per call, upper case.
- Power: after an answered 0xAE00, a 0xAE03 sends nothing more; 0xAE02 lets a
  later 0xAE00 be answered again.
- Vehicle status units are unconfirmed; the integers are passed through.

## REQUESTS

Changes needed in other crates. This crate does not edit them.

- `carlink-core`, `[iap2]` (`Iap2Config`): add the fields below and map them in
  `SessionTunables::from_config`, one line each:
  - `send_gate: bool = true`
  - `auth_first: bool = false`
  - `advertised_window: u8 = 0x7F`
  - `advertised_max_len: u16 = 0xFFFF`
  - `ack_session_mode: "zero" | "acked_session"`, default `zero`
  - `echo_detect_when_open: bool = true`
  - `eak_without_unacked_is_fatal: bool = true`
  - `send_time_update: bool = false`
  - `tz_offset_minutes: i16 = 0` and `dst_offset_minutes: i8 = 0`, for
    DeviceTimeUpdate (the driver passes 0 for both today)
  - `usb_transport_identifier: Option<String>`
  - `bluetooth_address: Option<String>`
  - `device_uuid: Option<String>`, plus `device_uuid_path` so the UUID is
    generated once and persisted
  - `challenge_ladder_rsa: Vec<usize> = [20, 32, 16]`
- `carlink-core` / `docs/ARCHITECTURE.md` §5.1: add typed events for the car's
  call control (spec 02 §6.4: InitiateCall, AcceptCall, EndCall, SwapCalls,
  MergeCalls, HoldStatusUpdate, MuteStatusUpdate, SendDTMF) and for HID
  reports (§6.7). Today they reach the daemon as `Iap2Event::Unhandled` with
  the raw message, every time they arrive.
- `docs/ARCHITECTURE.md` §5.1: `LinkDownReason` gained `OversizedPacket`.
- `carlinkd`: act on `Unhandled` for ids 0x415A..=0x4161 (translate to HFP)
  and 0x6802 (media keys).
- `carlinkd`: pass `SessionTunables` through `run_with_tunables` until the core
  fields exist. Persist `Modern` as the start strategy when `Down` carries
  `RejectionNotHonoured`.
- `docs/ARCHITECTURE.md` §5.1: `start()` "queues the detect sequence" is
  wrong. The phone never originates the detect on wired USB (spec 02 §2.1).
  `start()` only begins waiting for the car's detect and SYN.
