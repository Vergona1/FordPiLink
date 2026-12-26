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

let phone = start(cfg, PhoneDeps { events, speech, audio, settings }, shutdown).await?;

// Calls
let state = phone.telephony.call_state().await?;
phone.telephony.dial("+1 555 010 2030").await?;
phone.telephony.answer().await?;
phone.telephony.hang_up().await?;
phone.telephony.reject_waiting().await?;         // decline the second call
phone.telephony.swap_calls().await?;             // active <-> held
phone.telephony.hang_up_all().await?;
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

`dial` accepts digits, `+`, `*`, `#`, `,` (pause) and after a pause the letters A-D, plus
the spaces and punctuation people type, up to 80 characters. What follows a `;` or the
word for an extension (`x`, `ext`) is not dialled. Other letters are refused: without
them it would be another number. `send_dtmf`
accepts digits, `+`, `*`, `#` and A-D (no pause), up to 32 characters.

With a second call waiting, `answer` holds the current call and takes the new
one, `reject_waiting` declines it, and `swap_calls` is refused with `Denied`
(on the phone link a swap would answer the waiting call). `hang_up_all` ends the
waiting call too. PipeWire swaps only an active and a held call and refuses
`swap_calls` with a single one (its 1.4 source); that answer becomes
`NotSupported`. `hang_up` ends the foreground call: active, then outgoing, then
the shown one. A lone held call is ended through the phone link's "hang up all",
because PipeWire refuses `Hangup` on a held call.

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
| `alias` | `"FordPiLink"` | Name the Pi shows to the phone while pairing. |
| `pairing_timeout_s` | `180` | How long the pairing window stays open. |
| `auto_accept_pairing` | `false` | Accepts the passkey without a press on the screen. Use only for bench tests. |
| `bluetooth` | `true` | The adapter is on. Can be changed in Settings. |
| `bluetooth_with_car` | `false` | Bluetooth is on only while CarPlay runs, for a minute after, during a call, and while a phone is being paired. |
| `auto_connect` | `true` | Connects the paired phones, the last one connected first. Can be changed in Settings. |
| `play_audio` | `true` | The phone may play its music and videos here (A2DP). Off drops only that profile. Can be changed in Settings. |
| `to_spotify` | `true` | Spotify that plays on the phone moves to the player of the car while there is internet, and back to the phone before the loaded songs run out without it (`carlinkd/src/handover.rs`). Can be changed in Settings. |
| `reconnect_interval_s` | `10` | Interval between reconnect attempts after the first two minutes. |
| `pbap_enabled` | `true` | Downloads the phone book, the favourites and the newest 50 calls when the phone connects. |
| `contacts_cache_path` | `/var/lib/carlink/contacts.json` | Where the phone book cache is stored (mode 0600). |
| `contacts_refresh_min` | `720` | Downloads the phone book again after this many minutes while the phone stays connected, never during a call. `0`: only on connect. |
| `ringtone` | `true` | Plays a ringtone on the local alert sink (`media.alert_sink`) while a call rings. No car stream is opened for it. |
| `bridge_audio` | `true` | Routes call audio between the phone link and the car. |
| `hfp_input_node_pattern` | `""` | PipeWire node with the caller's voice: the first node whose name contains this text. Empty: found automatically. |
| `hfp_output_node_pattern` | `""` | PipeWire node that takes our voice, in the same way. |

Pairing authorises the phone as trusted, so reconnects need no prompt.

Reconnects are driven by the hands-free link, not by BlueZ's "Connected" flag.
While the link is down the Pi asks BlueZ to connect the HFP profile of one
phone at a time: at once, every 3 s for two minutes, then every
`reconnect_interval_s` for ever. The phone that was connected last comes first
(its address is kept in `last-phone` next to the phone book, mode 0600), then
the others in turn. A phone that is away costs about 6 s, one that is
connecting gets 20 s; only one request is in flight, with a pause of at least
1 s after it, because paging shares the antenna with Wi-Fi. Nothing is
attempted while pairing is open or another phone has hands-free. A phone that
refuses our key twice (its owner deleted the pairing) gives one toast and is
asked only every 5 minutes. One that is near and refuses the link five times in a
row (perhaps the truck's own Bluetooth has it) is asked after 30, 60, 120 and then
every 300 s, and one note on the screen says so. The schedule starts over when the car starts (the
CarPlay session comes up after at least a minute without one). A phone that its
owner disconnected is left alone until then, unless it comes back by itself. A
newer BlueZ gives the reason; with 5.82 the phone is called back once, and left
alone when that link is ended within a minute. The phone book has its own link
through obexd.

Most phones bring their music profile (A2DP) with hands-free; one that does not
is asked for it three times. `PhoneMusic` follows the transport and the player
(AVRCP) that BlueZ shows and presses its buttons. `carlinkd` passes the sound on.

An adapter that is missing is waited for, and its power follows `bluetooth`.

The pairing agent checks every 5 s that the bluetoothd it registered with is
still the one on the bus and sets everything up again when it was restarted.
Every BlueZ request is bounded to 5 s and the whole set-up to 10 s, so a
wedged daemon gives an error to the caller instead of blocking it. While BlueZ
cannot be reached, the reason is logged at warn once and again when it changes.

When no telephony service can be reached (no session bus, PipeWire older than
1.4, oFono not installed) the reason is logged at warn once, and again when it
changes. The usual cause is `carlinkd` running outside the user session:
`XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` must be set.

Each HFP audio node is taken from the first step that finds it: the configured
name pattern, then the nodes whose `api.bluez5.address` is the phone's (split
by media class), then the built-in name rules. The phone's nodes are opened
before the car stream, so a phone side that fails does not switch the car into
phone mode on every retry, and a call that ends while they open never opens it.

Call audio is bridged while a call is dialing, alerting, active or held. A
bridge that the car preempts is reopened after 10 s (2 s after other failures)
and "The car took the call audio" is shown once per call. When the bridge
cannot start because the phone's address is unknown or the car offers no
telephony stream, the log says which, once per call. With `bridge_audio =
false` no note about the missing sound is shown. The bridge is mono:
stereo chunks from either side are mixed down, with one warning per direction.

The phone is not asked for call audio before it has opened it once on this
hands-free link (its codec is known then): PipeWire 1.4.2 can crash otherwise.
It is not asked either while the car's own kit seems to have the call or after
that kit let it go, nor again after a request without an answer. A call that the
phone does not list after a restart of the telephony service gets its sound back
on the phone, because nothing here can play it. `docs/ARCHITECTURE.md` 5.6 has the reasons.

`CallState.battery` and `CallState.signal` use the 0 to 5 scale. With oFono both
come from its `Handsfree` and `NetworkRegistration` interfaces. With PipeWire
the battery comes from BlueZ's `Battery1` when BlueZ has it, and the signal is
always `None` because that service does not report one.

The phone book is read 5 s after the phone connects and never during a call: a
call that starts in the middle stops the read, and it begins again 5 s after that
call. obexd takes its bus name before it offers `Client1`, so each read asks every
2 s, for at most 30 s, until that interface is there. The daemon also starts obexd
when it starts itself: while obexd runs, it announces the Pi to phones as a reader
of phone books (service 112E).

| Log `reason` | Cause | Read again after |
| --- | --- | --- |
| `ServiceNotReady` | obexd or its `Client1` is missing. Not counted as a failure. | 5 s, three times, then every 10 min |
| `Refused` | OBEX 0x41, unauthorized | 1, 5, 30 min |
| `SwitchOff` | OBEX 0x43, forbidden | 1, 5, 30 min |
| `LinkTaken` | errno 111: the phone turned the link down | 30 s, 2 min, 10 min |
| `Timeout`, `Other` | no answer; anything else | 2, 10, 30 min |
| `NotAsked` | the list before it ended the session and no other one opened. Not a failure of this list. | 30 s, 2 min, 10 min |

"phone book empty" is a result of its own, read again like `SwitchOff`; the cache is
kept. After the last pause only a new connection or `contacts_refresh_min` reads
again. The rules are in `pbap`, without a bus. The log holds the error name and
number, never the address. `CallState::contacts` carries how the last read ended, and
`contacts_at_unix_ms` when contacts last came.

One session reads all three lists: `pb`, `fav` and `cch`. Each has a result and pauses
of its own. After anything but `Refused` and `SwitchOff` the next list gets a new session
(`pbap::read_lists`). `cch` is read again 5 s after a call. `Telephony::read_lists` reads
all three at once, the missing ones first; the `_asked` fields of `PhoneLists` say so until
each is there. Nothing is read during a call. Favourites and calls are in memory only
(`Telephony::phone_lists`), without photos, and go when another phone connects.

The download waits for the transfer's `PropertiesChanged` signals.
obexd removes the transfer object as it completes, so a status poll (every
500 ms, the fallback) that finds the object gone counts the transfer as
finished and lets the file decide. Opening the session is bounded to 30 s, every
other request to 5 s and the transfer to 60 s. A download that is cancelled
still closes its obexd session. Each distinct transfer status is logged
once.

`general.runtime_dir` must be mode 0700 and owned by the user that runs obexd
and `carlinkd`. The phone book is written there, and obexd creates the file
with its own umask.

## Not implemented or needing hardware

- The phone's own ringtone is not bridged. Spec 4.6 has the bridge carry it when
  the iPhone opens the audio link for in-band ringing; this crate bridges only
  while a call is dialing, alerting, active or held, and plays its own ringtone
  on `media.alert_sink` while ringing. The WirePlumber rule of spec 4.2
  (`node.autoconnect = false` on the `bluez_*` nodes) is required, or the
  in-band ring also plays on the default sink and the ring is doubled. Set
  `phone.ringtone = false` if the truck test shows the phone's ring reaching
  the car anyway.
- `reject_waiting` ends the waiting call through its own `Hangup` method
  (`AT+CHLD=0` in PipeWire 1.4). That the iPhone then declines it and keeps the
  current call is not confirmed.
- With PipeWire, a waiting call cannot be answered while the only other call is
  on hold (`HoldAndAnswer` needs an active call); `answer` returns `Denied`.
- No signal strength with the PipeWire backend, and its battery level depends on
  BlueZ exposing `Battery1` for the phone (not confirmed for an iPhone).
- While BlueZ does not answer, each PipeWire telephony read waits up to 2 s for
  it before it goes on with the last known phone details.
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

Covered by `cargo test -p carlink-phone` on any platform:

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
  reconnect schedule: density, order, rests, deleted pairings, the remembered
  phone (`reconnect`).
- The phone book (`pbap`): the reason and the pauses of each failure, a service
  that comes late, a call before and during a read, a phone that leaves, one read at
  a time, the empty book, the end of a transfer, and which file names are download
  leftovers.
- The log-once rules (`once`) and the level scale (`hfp`).
- When the phone is asked for call audio (`route`), and what the radio says of a call
  (`air`), from made-up packets.
- The service actor: reject waiting, swap and hang up all, ending a held call,
  the order of the HFP node search, no car stream while the phone side fails or
  for a call that ended meanwhile, incoming call naming, answer and hang up,
  waiting call,
  dial validation and refusal, bridge open and close, the phone-stays-on-phone
  toast, the ringtone yielding to call audio, mute, DTMF, phone book
  arrival during a call, immediate audio for a call right after a hang-up,
  the once-per-call preemption toast and its 10 s retry, no toast with
  `bridge_audio = false`, waiting for the phone address and the car stream,
  and shutdown.

Checked by cross-compilation only (`cargo check -p carlink-phone --target
aarch64-unknown-linux-gnu`): the D-Bus adapters in `src/linux/`, including the
bluetoothd restart check, the request time limits, the obexd session clean-up
and the few unit tests in that directory, which need a Linux host. They have
never run against a real BlueZ, PipeWire, oFono or obexd.

## Truck test checklist

Run these on the Pi with the iPhone, in this order.

1. Pairing: `start_pairing`, pair from the iPhone, confirm the 6-digit
   passkey on the screen, and check `watch()` reports the passkey and then
   the device in `devices`.
2. Reconnect: power-cycle the car. The phone reconnects a few seconds after
   Bluetooth and PipeWire are up.
3. Incoming call: the ringtone plays on the car speakers, the screen shows
   the caller, and answer from the screen connects the audio.
4. Audio: the car microphone reaches the caller and the caller is heard in the
   car. Check the level in both directions and that echo is acceptable.
5. Hang up from the phone and from the screen; media resumes within about one
   second.
6. Waiting call: a second call during a call is answered with hold and
   answer, and the first call is held. Then swap the two, decline a waiting
   call, and end all calls at once.
7. Dial from the contacts list, then DTMF from the keypad (an automated phone
   menu is a good test).
8. Mute: the far end hears nothing while muted.
9. Phone book: the log says "list of the phone read" with a count, and a contact name
   appears for an incoming call. If not, look up the `reason` above.
   Check that the phone book file is gone from the runtime directory.
10. Forget: the device is removed and no longer reconnects.

Assumptions to verify in the truck:

- The phone accepts the Pi as an HFP unit with wideband speech (16 kHz)
  and the car head unit or PipeWire stream accepts a telephony role.
- The phone's "Sync Contacts", "Phone Favorites" and "Phone Recents" are on for the Pi
  (Settings > Bluetooth > (i)). With the first one off it answers 0x41 or an empty book.
- What the phone answers while one of the last two is off is not known: refusals, empty
  lists and plain failures are all shown as "not shared".
- Whether 0x41 also comes from a phone that was paired while obexd did not run, or
  that has not been unlocked, and whether 111 means that the truck's own Bluetooth
  reads the phone book.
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
- `carlinkd`: map the car's call control and the steering-wheel hook and drop
  keys to `Telephony` (architecture section 6), and route
  `CallCommand::{RejectWaiting, Swap, HangUpAll}` to `reject_waiting`,
  `swap_calls` and `hang_up_all`. For "end the current call and accept", wait
  until `watch_calls` shows the first call gone before calling `answer`: a call
  still listed as active turns it into hold and answer.
- Install files: ship the WirePlumber configuration of spec 4.2, including the
  `node.autoconnect = false` rule.
- `carlinkd` and `carlink-airplay`: when `phone.bridge_audio` is `false`, or the
  car offers no telephony format, no telephony stream opens, so the
  `AudioStreamManager` never interrupts media for a call. The daemon should
  pause media while `CallState.status` is not `Idle` in that case.
