# carlink-phone

Hands-free calling for carlink: the Pi acts as the Bluetooth Hands-Free unit
and the iPhone as the Audio Gateway (spec `docs/spec/06-apps-phone.md`
section 4, architecture `docs/ARCHITECTURE.md` section 5.6).

The crate provides:

- `Telephony`: call state, dial, answer, hang up, DTMF, mute, contact search.
- `BluetoothPairing`: the pairing window, passkey confirmation, and forgetting
  devices.
- `vcard`: a tolerant vCard 3.0 reader for the phone book.
- `start(cfg, deps, shutdown)`: starts the subsystem. It never fails because
  hardware is missing; the handles answer `Unavailable` instead.

Everything except `src/linux/` is platform-neutral and tested with
`cargo test -p carlink-phone`. The Linux adapters talk to BlueZ, PipeWire
telephony (or oFono), and obexd over D-Bus through `zbus` (pure Rust).

## Usage

```rust
use std::sync::Arc;
use carlink_phone::{start, PhoneDeps};

let phone = start(cfg, PhoneDeps { events, speech, audio }, shutdown).await?;

// Calls
let state = phone.telephony.call_state().await?;
phone.telephony.dial("+1 555 010 2030").await?;
phone.telephony.answer().await?;
phone.telephony.hang_up().await?;
phone.telephony.send_dtmf("1#").await?;
phone.telephony.set_muted(true).await?;
let hits = phone.telephony.find_contacts("ana", 10).await?;
let mut calls = phone.telephony.watch_calls();   // watch::Receiver<CallState>

// Pairing (the UI drives this from the settings screen)
phone.bluetooth.start_pairing().await?;
phone.bluetooth.confirm_passkey(true).await?;
phone.bluetooth.cancel_pairing().await?;
phone.bluetooth.forget("AA:BB:CC:DD:EE:01").await?;
let mut pairing = phone.bluetooth.watch();       // watch::Receiver<PairingState>
```

`dial` accepts digits, `+`, `*`, `#`, `,` (pause) and the letters A-D, plus
the spaces and punctuation people type, up to 80 characters. `send_dtmf`
accepts digits, `+`, `*`, `#` and A-D (no pause), up to 32 characters.

Events reach the rest of the system on the `EventBus` as `CoreEvent::Call` and
`CoreEvent::Toast`. This crate does not publish `CoreEvent::MediaInterrupted`:
opening the car telephony stream (call audio) and playing the ringtone on the
alert sink make the `AudioStreamManager` in `carlink-airplay` interrupt and
resume media.

## Configuration

Section `[phone]` of the carlink configuration:

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | Starts the subsystem. When `false` every call returns `Unavailable`. |
| `backend` | `"auto"` | `"auto"` tries `"pipewire_telephony"`, then `"ofono"`. The two names force one. |
| `adapter` | `"hci0"` | BlueZ adapter used for pairing and reconnects. |
| `alias` | `"Bronco"` | Name the Pi shows to the phone while pairing. |
| `pairing_timeout_s` | `180` | How long the pairing window stays open. |
| `auto_accept_pairing` | `false` | Accepts the passkey without a press on the screen. Use only for bench tests. |
| `auto_connect` | `true` | Reconnects a known phone every `reconnect_interval_s`. |
| `reconnect_interval_s` | `15` | Interval between reconnect attempts. |
| `pbap_enabled` | `true` | Downloads the phone book when the phone connects. |
| `contacts_cache_path` | `/var/lib/carlink/contacts.json` | Where the phone book cache is stored (mode 0600). |
| `contacts_refresh_min` | `720` | Not used by this crate yet. The phone book refreshes on each connect only. |
| `ringtone` | `true` | Plays a ringtone on the local alert sink (`media.alert_sink`) while a call rings. No car stream is opened for it. |
| `bridge_audio` | `true` | Routes call audio between the phone link and the car. |

Pairing authorises the phone as trusted, so reconnects need no prompt.

Reconnects are driven by the hands-free link, not by BlueZ's "Connected" flag.
While the link is down the Pi asks BlueZ to connect the phone's HFP profile on
a schedule of 0, 2, 5, 10 and 20 s after the link went down, then every
`reconnect_interval_s`. Each request is bounded to 20 s and only one is in
flight at a time, so an attempt that is still waiting on BlueZ delays the next.

When no telephony service can be reached (no session bus, PipeWire older than
1.4, oFono not installed) the reason is logged at warn once, and again when it
changes. The usual cause is `carlinkd` running outside the user session:
`XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` must be set.

Call audio is bridged while a call is dialing, alerting, active or held. A
bridge that the car preempts is reopened after 10 s (2 s after other failures)
and "The car took the call audio" is shown once per call. When the bridge
cannot start because the phone's address is unknown or the car offers no
telephony stream, the log says which, once per call. With `bridge_audio =
false` no "Call audio stays on the phone" toast is shown. The bridge is mono:
stereo chunks from either side are mixed down, with one warning per direction.

The phone book download waits for the transfer's `PropertiesChanged` signals.
obexd removes the transfer object as it completes, so a status poll (every
500 ms, the fallback) that finds the object gone counts the transfer as
finished and lets the file decide. Each distinct transfer status is logged
once.

`general.runtime_dir` must be mode 0700 and owned by the user that runs obexd
and `carlinkd`. The phone book is written there, and obexd creates the file
with its own umask.

## Not implemented or needing hardware

- Swap calls and hang up all (spec 4.5): not offered by the backends here.
- `CallState.signal` and `CallState.battery` are always `None`. oFono's
  `Handsfree` and `NetworkRegistration` interfaces could supply them.
- The steering-wheel hook and drop mapping (spec 4.5) is not wired here.
- A waiting call cannot be declined. Answer with hold swaps to it; there is no
  reject for the second call.
- `contacts_refresh_min` is read by no code.
- Nothing under `src/linux/` has run against a real BlueZ, PipeWire, oFono or
  obexd. Node names, media classes, the telephony profile name and the oFono
  modem properties are spec-UNCONFIRMED; the lookups are tolerant and the
  first contact of each session is logged so they can be tuned in the truck.

## Privacy

- Phone numbers, names and contact data are never logged. Logs carry counts
  and states only.
- The phone book is downloaded to a temporary file in the runtime directory,
  parsed, and deleted. A drop guard deletes it when the download is cancelled
  (phone disconnects, shutdown), and files left by a killed process
  (`pbap-<pid>-<n>.vcf`) are deleted before the next download. The cache file
  is written atomically with mode 0600.
- Only the first 5000 contacts and 8 numbers per contact are kept, and files
  above 8 MiB are rejected.

## Dependencies

- `zbus` with `proxy` and `service` features (Linux target only), pure Rust.
- `futures-util` for the signal streams (Linux target only).
- No C libraries are linked. Call audio uses the existing `LocalAudio`
  service to find PipeWire nodes; the crate does not create PipeWire links
  itself.

## What is tested where

Covered by `cargo test -p carlink-phone` on any platform (98 tests):

- Number normalisation and DTMF validation.
- The call state machine (`hfp`, `call`): remote states, primary and waiting
  call selection, hold, mute, and the `snapshot()` mapping.
- vCard parsing, including folding, quoted-printable, limits, and malformed
  input.
- Contact cache round trip and search ranking.
- Resampler continuity across blocks, the anti-alias low-pass, level meter,
  ringtone timing, and the bridge loop, including the stereo mix-down and a
  full or closed queue on either side.
- The pairing window, passkey timeout, single pending confirmation, and the
  reconnect schedule.
- The phone-book transfer decision (`pbap`): complete, error, still running,
  transfer object gone, and which file names are download leftovers.
- The service actor: incoming call naming, answer and hang up, waiting call,
  dial validation and refusal, bridge open and close, the phone-stays-on-phone
  toast, the ringtone yielding to call audio, mute, DTMF, phone book
  arrival during a call, immediate audio for a call right after a hang-up,
  the once-per-call preemption toast and its 10 s retry, no toast with
  `bridge_audio = false`, waiting for the phone address and the car stream,
  and shutdown.

Checked by cross-compilation only (`cargo check -p carlink-phone --target
aarch64-unknown-linux-gnu`): the D-Bus adapters in `src/linux/`. They have
never run against a real BlueZ, PipeWire, oFono or obexd.

## Truck test checklist

Run these on the Pi with the iPhone, in this order.

1. Pairing: `start_pairing`, pair from the iPhone, confirm the 6-digit
   passkey on the screen, and check `watch()` reports the passkey and then
   the device in `devices`.
2. Reconnect: power-cycle the car. The phone reconnects within
   `reconnect_interval_s` plus a few seconds.
3. Incoming call: the ringtone plays on the car speakers, the screen shows
   the caller, and answer from the screen connects the audio.
4. Audio: the car microphone reaches the caller and the caller is heard in the
   car. Check the level in both directions and that echo is acceptable.
5. Hang up from the phone and from the screen; media resumes within about one
   second.
6. Waiting call: a second call during a call is answered with hold and
   answer, and the first call is held.
7. Dial from the contacts list, then DTMF from the keypad (an automated phone
   menu is a good test).
8. Mute: the far end hears nothing while muted.
9. Phone book: after connect, a contact name appears for an incoming call.
   Check that the phone book file is gone from the runtime directory.
10. Forget: the device is removed and no longer reconnects.

Assumptions to verify in the truck:

- The phone accepts the Pi as an HFP unit with wideband speech (16 kHz)
  and the car head unit or PipeWire stream accepts a telephony role.
- The phone's "Sync Contacts" option is enabled for the Pi, or the phone book
  is empty.
- BlueZ treats the Pi as trusted after pairing, so reconnects need no prompt.
- Call state updates arrive within about one second of the phone's change.
- Linear interpolation (after a low-pass when decimating) is acceptable for the resampling
  (tune if the voice sounds dull or harsh).
- The ringtone plays on `media.alert_sink` at 48 kHz mono; PipeWire upmixes it
  to the sink's stereo.
- The HFP node names `bluez_input.<ADDR>` and `bluez_output.<ADDR>` (and the
  fallback that matches any `bluez` node carrying the address) are spec-
  UNCONFIRMED. A miss logs the PipeWire node list once per call at info.
- obexd announces the end of a transfer with a `PropertiesChanged` signal on
  the transfer path (under the session path) and then removes the object. If
  the signal is missed and the object is gone, the file is parsed as it is; a
  transfer that failed that way can yield a shortened phone book.
- The car preempting the telephony stream is rare enough that a 10 s reopen
  pause is right.
- The phone's oFono hands-free modem is powered on by this crate (`Powered`
  set once per modem path), and `HoldAndAnswer` is the call-waiting action.

## REQUESTS

These belong to other crates and are not changed here.

- `carlinkd`: call `carlink_phone::start` with the event bus, speech and audio
  handles, and pass the returned `Phone` to the UI and the IPC layer. The
  pairing window needs the system bus.
- `carlink-core` config schema: `contacts_refresh_min` is read by no code in
  this crate. Either implement the periodic refresh (a follow-up here) or
  remove the key from the schema.
- `carlink-core` `PhoneConfig`: add `hfp_input_node_pattern` and
  `hfp_output_node_pattern` (empty means automatic). When set, they replace the
  automatic node search. Property-based matching on `api.bluez5.address` in
  `LocalAudio` would be more reliable than name matching; it needs a new
  `LocalAudio` method.
- `carlink-core` `CallState`: add a waiting-call field (number and name) so the
  shell can show Answer and Decline for a second call. Today the UI cannot see
  a waiting call.
- `carlinkd` and `carlink-airplay`: when `phone.bridge_audio` is `false`, or the
  car offers no telephony format, no telephony stream opens, so the
  `AudioStreamManager` never interrupts media for a call. The daemon should
  pause media while `CallState.status` is not `Idle` in that case.
