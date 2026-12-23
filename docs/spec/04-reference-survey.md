# 04 — Reference survey: engineering inputs for the Pi 5 CarPlay sender

Status: specification input. Written from a read-only survey of six reference repositories plus
kernel / Raspberry Pi / crates.io documentation fetched on 2026-12-23.

Conventions:

- **"Sender" / "phone side" / "device (iAP2 sense)"** = the role this project implements: the thing the
  car believes is an iPhone. **"Receiver" / "accessory" / "head unit" (HU)** = the car.
- Paths in `code font` that start with a project name (`orangecar/...`, `catplay/...`) are locations in
  the reference checkouts where the fact was learned. Implementers are expected to work from this
  document, not from those files.
- **UNCONFIRMED** marks anything inferred, extrapolated to the Pi 5 / Ford, or not verified in a source.
- Nothing in this document has been tested on a Ford SYNC 4 unit. See section 8.

---

## 1. One-page conclusions

1. **Only one reference is a direct precedent: `orangecar`.** It is a Rust wired-CarPlay *sender* that
   renders its own UI (web dashboard) and has run for 70+ minute sessions in one production car
   (Jaguar F-PACE, Harman InControl Touch Pro, legacy receiver `srcvers 280.33.12.1`). Everything in it was
   measured on that one car.
2. **`catplay` is the second relevant one**: a Rust dual-role stack (receiver towards an iPhone,
   transmitter towards a car) for commercial dongle hardware, reported working on 8 head-unit families.
   It has **no license file**; treat it as all-rights-reserved and use it only to cross-check wire facts.
3. `carlife-to-carplay` (Kotlin, MIT) is a *wireless* CarPlay sender on an Android phone, tested on one
   2025 Buick; it is the only reference showing the sender flow against a **modern** receiver
   (mandatory HomeKit pair-setup/pair-verify, encrypted RTSP, MFi-SAP, AAC audio, second screen).
4. `DiPlay` and `playport` are CarPlay **receivers** (the car role). They are useful only as a description
   of what the other end expects, and as a bench peer. `tesla-carplay` is unrelated plumbing around a
   commercial dongle (Node.js).
5. **A wired CarPlay sender must change USB role mid-connection.** It first enumerates as a USB *device*
   (Apple VID/PID, four configurations), the car sends a vendor request, and the sender must then become
   USB *host* on the same port while the car re-enumerates as a USB device exposing iAP2 (bulk) +
   CDC-NCM. A gadget-only design is not sufficient. (`orangecar/docs/protocol.md` §1–2;
   `catplay/usb/catplay_iap2_usb_host/src/carplay_phone_gadget.rs` state names.)
6. **No MFi chip is needed on the sender side.** In iAP2 the accessory (car) proves itself to the device;
   the sender is the verifier and may accept the certificate/signature without checking
   (`orangecar/docs/protocol.md` §3.5). MFi key material is only needed by receiver-role projects
   (`playport/README.md`, `DiPlay/README.md`, `catplay/README.md` "MFi chip is a requirement").
7. **None of the six projects reports testing against Ford SYNC 4.** The only Ford mention is a Ford
   "SYNC+" Android head unit (China market, i.MX8, Android 8.1) in `DiPlay`, which is DiPlay running *on*
   the head unit as a receiver — not relevant to our role.
8. **The single-cable power requirement conflicts with two reference findings** (section 7.5): orangecar
   states that a car USB port could not power its board, and it measured the car **cycling VBUS for
   ~220 ms during the role switch**. A Pi 5 powered only from that VBUS has no hold-up. This is the
   largest open hardware risk and must be resolved by measurement on the Bronco.

---

## 2. Comparison table

| Project | Role | Language | License (as stated in repo) | Last commit in checkout | Transport | Head units reported working |
|---|---|---|---|---|---|---|
| orangecar | **Sender**, own UI | Rust (edition 2024) | README: "GPL-3.0"; `LICENSE` = GNU GPL v3 text. No SPDX identifier and no `license` field in any `Cargo.toml` | 2026-10-10 | Wired USB | Jaguar F-PACE (Harman InControl Touch Pro), only |
| catplay | Dual: receiver for iPhone + **sender** to car (dongle firmware) | Rust (edition 2024) + C kernel module | **none** (no LICENSE/COPYING; no `license` in Cargo manifests). The bundled kernel module sources carry `SPDX-License-Identifier: GPL-2.0` headers | 2026-12-17 | Wired USB to car; Wi-Fi/BT or USB to phone | Mercedes NTG5.5, MBUX NTG6.0, SEAT/VW MIB2 (TechniSat), Audi/Porsche MIB2 (Harman), Mazda 3 (Desay SV), Peugeot NAC W3/W4 (Continental), Hyundai Mobis |
| playport | Receiver (car role) in a browser | Kotlin/JVM + TypeScript + Swift | README badge "GPL-3.0"; `LICENSE` = GNU GPL v3 text. No SPDX id | 2026-10-01 | Wireless only | n/a (it *is* the head unit); tested on macOS with an iPhone |
| DiPlay | Receiver (car role) Android app for BYD head units | Kotlin/Android + JNI C | `LICENSE` = GNU GPL v3 text; one UI file marked "AGPL-3.0-only" per its notices file. No SPDX id at repo level | 2026-12-22 | Wired + wireless | n/a (runs on BYD DiLink, Geely, Denza etc. head units) |
| carlife-to-carplay | **Sender** on an Android phone (re-projects Baidu CarLife) | Kotlin/Android | `LICENSE` = "MIT License" text. No SPDX id | 2026-11-01 | **Wireless** only | 2025 Buick (model code E2LB), with an open 13 s disconnect problem |
| tesla-carplay | Web viewer around a Carlinkit dongle | Node.js | `LICENSE` = 3-clause BSD-style text (third clause names "DMTF"). No SPDX id | 2025-07-12 | n/a | n/a (Tesla browser) |

Licensing consequence for this project: the implementation must be original. orangecar/playport/DiPlay
are copyleft (GPL v3); catplay grants no licence at all. Only protocol facts (byte layouts, identifiers,
sequences, timings) are taken from them, and each is cited here so it can be re-verified on the wire.

---

## 3. orangecar (primary reference)

Sources: `orangecar/README.md`, `orangecar/docs/{architecture,hardware,protocol,tested-vehicles,reverse-engineering-notes,troubleshooting}.md`,
`orangecar/kernel/README.md`, `orangecar/carplay/README.md`, `orangecar/THIRD_PARTY.md`,
`orangecar/{,carplay/,app/,agent/}Cargo.toml`, module doc headers under `orangecar/carplay/src/stream/`.

### 3.1 What it is

An Orange Pi 5 Plus (Rockchip RK3588, 4×A76 + 4×A55, Mali-G610) that plugs into a car's wired CarPlay
port, presents itself as an iPhone, and shows a locally rendered web dashboard (navigation, music, OBD-II,
4G, calls) on the car screen, with car touch, steering-wheel keys, car speakers, car microphone and car GPS.

Maturity: one author, one car, daily-driven; first sustained session 2026-09-25 (timeline in
`docs/reverse-engineering-notes.md` §11). Telephony/alert audio, initial screen sync and screen hand-back
are bench-tested but marked unverified on the car by the authors.

### 3.2 Workspace layout

| Crate (path) | Binary | Purpose |
|---|---|---|
| `carplay/` (`rascar-carplay`) | `rascar-carplay` (root) | The sender: USB gadget, role switch, USB host, iAP2, CDC-NCM bring-up, mDNS, AirPlay/CarPlay RTSP session, streams. Also launches the kiosk compositor + browser. |
| `app/` (`rascar-app`) | `rascar-app` (user) | Dashboard backend: axum HTTP + WebSocket on :8080, static frontend, GPS/OBD/media/maps/4G/phone services. |
| `agent/` (`rascar-agent`) | `rascar-agent`, `rascar-release` | Optional signed OTA and log upload. Not on the CarPlay path. |
| `experimental/bridge`, `experimental/headunit` | — | Android Auto experiments (dead end as a sender: the HU authenticates the phone with a Google-signed certificate). |
| `kernel/cdc_ncm/` | — | Patch + build script for the host-side CDC-NCM driver. |
| `setup/` | — | systemd units, udev rules, networkd files, installer. |
| `tools/bench/` | — | Python simulated head unit (CarPlay receiver simulator) and a session-survival test. |

Module split inside `carplay/src` (`carplay/README.md`): `usb/` (configfs gadget, FunctionFS ep0 loop,
optional iAP2-over-HID), `iap2/` (packet, link, control, now-playing), `host/` (role switch, USB host
discovery/claim, NCM bring-up, raw mDNS responder for `_carplay-ctrl`), `airplay/` (RTSP client, bplist,
HomeKit pairing, FairPlay (unused on the car), CarPlay session, HID descriptor parser), `stream/`
(render launcher, Wayland capture, video encode + packetise, stream crypto, audio capture, call/mic,
input injection, car keys, screen hand-back), plus `headunit.rs`, `gps_clock.rs`, `debug.rs`.

### 3.3 Third-party dependencies

Rust crates declared in `carplay/Cargo.toml`: tokio 1 (full), anyhow 1, tracing 0.1,
tracing-subscriber 0.3, clap 4, nix 0.29 (fs, ioctl, poll), libc 0.2, socket2 0.6, bytes 1, hex 0.4,
thiserror 1, async-trait 0.1, **nusb 0.2.5** (tokio feature; USB host side), serde_json 1,
wayland-client 0.31, wayland-protocols 0.32, wayland-protocols-wlr 0.3, memmap2 0.9, plist 1.7,
num-bigint 0.4 (hand-rolled SRP-6a), ed25519-dalek 2, x25519-dalek 2, chacha20poly1305 0.10, hkdf 0.12,
sha2 0.10, rand 0.8, aes 0.8, ctr 0.9, x11rb 0.13 (XTest fallback path).

`app/`: axum 0.8, tower-http 0.6, reqwest 0.12 (rustls), rustls 0.23, ical, chrono, tokio-serial 5,
rusqlite 0.31 (bundled), tokio-tungstenite 0.28, etc. `agent/`: ring 0.17, base64, flate2, tar.

External programs it shells out to (not crates): `ffmpeg` (libx264, libopenh264 fallback), `cage`,
`wlr-randr`, Chromium, `parec`/`pactl` (PulseAudio), `avahi-browse`, `ip`, `resolvectl`, `mpv`.

Code provenance (`THIRD_PARTY.md`): iAP2 link/control derived from `usenocturne/iap2-rs` (GPL-3.0);
RTSP/bplist/pairing/FairPlay/stream-cipher blocks ported from `omarroth/doubletake` (LGPL-3.0);
`cdc_ncm` patch against Linux (GPL-2.0). catplay was used only to check wire facts. It also names
`lvalen91/carplayd` and `shilapi/xcertplay` as sources of iAP2 message identifiers, and a commercial
dongle's firmware/captures as the source of the phone-side USB recipe.

### 3.4 Processes and IPC (`docs/architecture.md`)

Three long-lived programs:

1. `rascar-carplay` (root, systemd `Restart=always`, `RestartSec=20`, **one process run = one connection
   attempt**; on any failure the process exits and systemd starts a clean one).
2. `rascar-app` (normal user): UI backend on TCP 8080.
3. Kiosk: `cage` (wlroots kiosk compositor, headless backend, GLES renderer on `/dev/dri/renderD128`,
   private runtime dir) running Chromium (`--ozone-platform=wayland`, ANGLE/GLES). Started **by**
   `rascar-carplay`, pre-warmed ~2 s after the attempt begins so a keyframe exists when the car asks.

Local IPC (all loopback, fire-and-forget UDP text datagrams):

| Endpoint | Listener | Sender | Payload |
|---|---|---|---|
| UDP 127.0.0.1:7702 | app | carplay | touch echo `p\|d\|r x y` (drag rate-limited to 33 ms) |
| UDP 127.0.0.1:7703 | carplay | app | `call 1/0`, `ring 1/0`, repeated as heartbeat; a state expires 8 s after its last heartbeat |
| UDP 127.0.0.1:7704 | carplay (only during a session) | app | `screen car` / `screen phone` (give the screen to the native UI / take it back). "Port is bound" doubles as "session is live". |
| UDP 127.0.0.1:7705 | app | carplay | `key <name>` (next, previous, play, pause, hook…) |
| HTTP 127.0.0.1:8080 `/api/media` | app | carplay | polled at 1 Hz → iAP2 NowPlaying |
| file `car-gps.nmea` | written by carplay | read by app | car NMEA sentences, checksum-validated |
| TCP *:7100 | carplay | (car, in theory) | `_carplay-ctrl` control port; the Jaguar never connected to it |

Design rules worth copying: the car's timers are not negotiable, so nothing slow (network-online, Wi-Fi,
updates) may be ordered before the sender; one attempt per process; assume power vanishes at any instant;
log every attempt with enough detail to debug offline; prefer the car's GPS/mic/speakers.

### 3.5 Run phases (state machine of one attempt)

Phase names are the reference's log markers (`docs/architecture.md`, `carplay/README.md`).

| Phase | Action | Exit condition | Reference timing (Jaguar) |
|---|---|---|---|
| 1a | Create configfs gadget `carplay`: idVendor `0x05AC`, idProduct `0x12A8`, bcdDevice `0x1001`, bcdUSB `0x0200` (wire showed `0x0210` + BOS), class 0/0/0, EP0 64, strings `Apple Inc.` / `iPhone`, 40-hex-char serial (random once, persisted), **four configurations**; `max_speed` left unset (high speed mandatory) | created | — |
| 1b | One FunctionFS instance per configuration; write v2 descriptors with flags `HAS_FS_DESC\|HAS_HS_DESC\|ALL_CTRL_RECIP\|CONFIG0_SETUP`; keep all ep0 fds open | descriptors written | — |
| 1c | Bind UDC | bound | t+2.0 s after process start |
| 1d | Serve ep0: HID SET_IDLE; GET_DESCRIPTOR(HID report, 208 bytes); vendor IN `bmRequestType 0xC0, bRequest 0x53, wLength 4` → reply `01 00 00 00`; vendor OUT `0x40/0x40` (wValue 500, wIndex 1000: charging) → ACK; vendor OUT **`0x40/0x51`, wValue 1** = "become USB host" → ACK then leave phase | role-switch request | car awake: 0.7–1.3 s after `C0 53`; cold car: 22–27 s after car power-on, same enumeration |
| 3 | Remove gadget completely; wait 10 ms; write usbcore quirk for the car's VID:PID; (RK3588: unbind Type-C driver); switch controller to host; verify after 300 ms; poll every 25 ms (≤20 s) for the car's USB device on that controller only; set `power/control=on`; claim the iAP2 interface | bulk pipe open | car enumerates 0.55 or 1.1 s after the switch |
| 2 | iAP2 as *device*: echo detect bytes `FF 55 02 00 EE 10`; car sends SYN, we answer SYN\|ACK; identification (`0x1D00`→`0x1D01`→`0x1D02`); authentication (`0xAA00`→`0xAA01`→`0xAA02`→`0xAA03`→`0xAA05`), accepted blindly; post-auth burst | "SessionReady" | 1–4 s; car drops USB ~4 s after enumerating if it gets no SYN\|ACK |
| 4 | Keep servicing iAP2 (location, power, now playing). Bring up the CDC-NCM netif (IPv6 link-local, DAD off), find the car's fe80 address (ping `ff02::1`, read neighbour table), announce `_carplay-ctrl._tcp` | AirPlay endpoint known | ~1.5 s |
| 4/5 | TCP to `[car fe80%if]:7000`; RTSP `SETUP /setup` (binary plist, `et=1`), `GET /info`, open event channel to `eventPort`, `RECORD`, `POST /command modesChanged`, `SETUP` screen stream (type 110) → TCP `dataPort`, video; `SETUP` audio (type 100) → RTP/UDP; `/feedback` + keepalives at 1 Hz | streaming until car/cable disappears | screen SETUP +0.5–0.7 s, first frame +0.2–0.7 s |

Configurations presented in phase 1 (the car selects **configuration 2**):

| bConfigurationValue | iConfiguration string | Interfaces |
|---|---|---|
| 1 | `PTP` | still-image `06/01/01`: bulk OUT, bulk IN, interrupt IN |
| 2 | `iPod USB Interface` | USB Audio (kernel `f_uac1`) + **HID `03/00/00`** with interrupt IN (mps 64) |
| 3 | `PTP + Apple Mobile Device` | PTP + vendor `FF/FE/02` ("Apple USB Multiplexor"): bulk OUT/IN |
| 4 | `PTP + Apple Mobile Device + Apple USB Ethernet` | PTP + mux + vendor `FF/FD/01` (alt 0 empty, alt 1 bulk IN/OUT) |

Minimum the Jaguar needed before it sent the role switch: four iPhone-style configurations at high speed;
a HID interface in configuration 2 whose report descriptor is served; `C0 53` answered `01 00 00 00`;
`40 40` ACKed. A single-configuration gadget never received the role switch.
(`docs/protocol.md` §1.2, §1.5.)

What the Jaguar looked like after the switch: VID:PID `8086:9999`, "Wind River Systems" / "Gadget MFi
v0.1", one configuration with IF0 vendor `FF/F0/00` bulk IN `0x81`/OUT `0x02` (iAP2), IF1 CDC-NCM control
`02/0D/00` (interrupt IN `0x85`), IF2 CDC data `0A/00/01` (alt 1: bulk IN `0x83`/OUT `0x04`). The
reference identifies "the car" by topology (only devices under the role-switched controller; first `0xFF`
interface with a bulk pair = iAP2; `02/0D` = NCM), **not** by VID:PID. (`docs/protocol.md` §2.2.)

### 3.6 Screen path: render → capture → encode → packetise

(`docs/architecture.md` "The screen path"; `carplay/src/stream/{render,wlcapture,video}.rs` headers;
`docs/protocol.md` §6.4.)

1. **Render.** Headless wlroots compositor (cage) output is set with `wlr-randr` to the display size read
   from the car's `/info` (`displays[0].widthPixels/heightPixels`; 1200×512 on the Jaguar; fallback
   800×480) at the stream frame rate. Chromium renders the dashboard with GPU acceleration.
2. **Capture.** An in-process `wlr-screencopy-unstable-v1` client requests a **full output copy every
   frame regardless of damage** (the car wants a steady rate; a damage-driven recorder emitted nothing on
   a still page). Preferred target is a linear DMA-BUF allocated from `/dev/dma_heap/system` (GPU blit;
   compositor ≈5 % of a core); `wl_shm` is the fallback (50–63 % of a core on Mali because of CPU
   de-tiling). The next copy is requested before the current frame is written out (double buffering),
   holding ~25 fps.
3. **Encode.** Raw frames are piped to an `ffmpeg` child process. Settings: H.264 **baseline**, yuv420p,
   libx264 `superfast` + `zerolatency` (`ultrafast` was rejected: it disables deblocking), no B-frames,
   GOP = 15 frames (`-g 15 -keyint_min 15 -sc_threshold 0`), SPS/PPS repeated with each IDR, bitrate
   target = maxrate = bufsize = 3000 kbit/s, no explicit level, Annex-B output. Fallback encoder
   libopenh264 constrained baseline. Frame rate default 30, 20–25 used in the car. Cost: 0.5–0.8 of one
   A76 core at 1200×512@25; whole pipeline ≈0.9 core.
4. **Packetise.** One access unit (AUD NALs dropped, NALs converted to 4-byte big-endian length prefixes)
   per screen packet with a 128-byte little-endian header: `u32 body_size` @0, `u8 opcode` @4, 3 small
   params @5..8 (byte 6 = flags), 15×`u64` params @8. Opcodes: 1 = VideoConfig (flags `|= 0x04`, width
   and height as f32 LE at bytes 16..20 and 20..24, payload = `avcC` record, plaintext); 0 = VideoFrame
   (params[0] = NTP 32.32 timestamp, payload encrypted); 2 = keepalive (empty); 5 = keepalive with a
   42-byte empty-dict bplist body. Sent over TCP (`TCP_NODELAY`) to the `dataPort` returned by the screen
   `SETUP`.
5. **Encryption (legacy `et=1` path)**: AES-128-CTR, key = first 16 bytes of
   SHA-512("AirPlayStreamKey" ‖ decimal(streamConnectionID) ‖ 16 zero bytes), IV likewise with
   "AirPlayStreamIV"; big-endian counter; keystream continuous across frames; only VideoFrame payloads
   encrypted. Paired sessions instead use ChaCha20-Poly1305 keyed by HKDF-SHA512 from the pair-verify
   secret (salt `"DataStream-Salt" ‖ id`, info `"DataStream-Output-Encryption-Key"`), nonce = 4 zero bytes
   ‖ LE64 counter, AAD = the 128-byte header.
6. **Flow control.** On the car's `forceKeyFrame`, P-frames are withheld until the next IDR and VideoConfig
   is resent. If a P-frame is dropped under congestion, all P-frames are dropped until the next IDR. A
   socket write blocked >2 s ends the session.

### 3.7 Audio routing

(`docs/architecture.md` "Audio, touch and keys"; `docs/protocol.md` §6.5; `stream/{audio,call}.rs` headers.)

- **Media out.** All local players (browser, mpv) play into the user's PulseAudio default sink. The
  sender runs `parec` on that sink's monitor (s16le) and sends it as the CarPlay main-audio stream:
  RTP over UDP to the car's `dataPort`, 12-byte RTP header (`0x80`, PT 100, SSRC 0), **352 frames per
  packet**, 48 kHz/16-bit/stereo, **big-endian PCM**, plaintext on the `et=1` path. Silence (zeros) is
  sent when the source is quiet for >200 ms so the stream never stops. A log line every 10 s reports the
  RMS level sent.
- **Format selection** comes from the car's `/info.audioFormats` bitmasks (Jaguar media `0x8000` = bit 15
  = PCM 48k/16/2; telephony `0x54`; alert `0x800`).
- **Calls / microphone.** The only way to get the car microphone is a main-audio stream with
  `audioType: "telephony"`, `input: true` and our own `dataPort`; it is announced by `modesChanged` with
  `phoneCall` owned by the controller. Order: TEARDOWN media stream → `modesChanged(phoneCall=1)` → SETUP
  telephony; reverse at call end. The car's mic RTP is fed into a virtual PulseAudio source ("Car
  microphone") made default for the duration of the call. Ringtones use a separate `alert` stream.
  Reference status: bench-tested, unverified on the car.
- **Resource ownership.** Never tell the car it owns MainAudio and then open an audio stream (the Jaguar
  stopped reading video and dropped USB). After accepting any car `changeModes` (borrow/unborrow), reply,
  then send a fresh `modesChanged` with the resulting state, otherwise audio stays silent.

### 3.8 Touch and key injection

(`docs/protocol.md` §6.6; `stream/input.rs` header.)

- The sender registers no HID devices. The car lists its own in `/info.hidDevices[]` (`uuid`, `name`,
  `hidDescriptor`) and sends `POST /command {type:"hidSendReport", uuid, hidReport}` on the event channel.
- Report layouts must be derived by parsing each HID report descriptor at run time. Jaguar example:
  touch = 5 bytes (bit 0 tip switch, X u16 LE, Y u16 LE, logical range 0..32767, no report id); telephony
  keypad and consumer keypad = 1-byte arrays.
- Touch coordinates are scaled from the HID **logical** range to the capture size (scaling from the pixel
  size put every touch in one corner) and injected through a **uinput virtual touchscreen with
  `INPUT_PROP_DIRECT`**, which the headless compositor reads via libinput and delivers to the browser as
  touch events. (X11 fallback used XTest.)
- Keys are converted to press/release edges and forwarded to the UI process.

### 3.9 Hardware used and why

(`docs/hardware.md`.)

| Item | Why |
|---|---|
| Orange Pi 5 Plus (16 GB; ~1.2 GB used) | Its USB-C data port is a dwc3 controller with `dr_mode="otg"` that can be flipped device→host at run time; mainline GPU driver (panthor) for the kiosk |
| Separate fixed-5 V power input fed by a 12 V→5 V supply (≥5 V/4 A) | "The car's USB port is not enough": on car USB power the NVMe dropped off PCIe under load (4 times in one evening). The board has two USB-C ports: one power-only, one OTG data. |
| NVMe SSD | Root fs; main source of brown-out failures |
| One short direct USB cable to the car | Hubs/extensions caused `-71` errors and port disables |
| M.2 Wi-Fi/BT card, USB BT dongle, ELM327, SIM7600 4G modem | Debug hotspot, OBD, internet/calls (board has no radio) |

Stated rules: **do not power the board from the CarPlay port; do not back-feed VBUS** (the car remains the
VBUS source on that port even after the board becomes USB host; the board's own VBUS regulator stays off).
The car announced a 2100 mA budget over iAP2 (`PowerSourceUpdate`) and sent the 500/1000 mA charging
request, but the authors consider that an iPhone-charging budget.

No hardware H.264: the RK3588 encoder is not usable for H.264 on mainline Linux, hence software x264.

### 3.10 Kernel changes and why

(`kernel/README.md`; `docs/protocol.md` §2.3, §4.)

**(a) Out-of-tree patched `cdc_ncm` host driver** (diff against Linux 6.18.20, module version tag
`rascar-3`). Needed because the Jaguar's USB gadget misbehaves with the stock driver:

| # | Problem with stock driver | Patch behaviour |
|---|---|---|
| 1 | The Ethernet functional descriptor's `iMACAddress` string is not 12 hex digits → bind fails, no netif | Fall back to a random locally administered MAC and continue |
| 2 | Stock waits 10–20 ms after SET_CONFIGURATION before selecting the data interface alt setting; this HU faults (`-71`, device drops, "can't set config #1") | Wait **220 ms** before the alt-setting switch (value used by a shipping CarPlay dongle) |
| 3 | Generic NTB sizes not honoured | Cap initial NTB sizes at **RX 12288 / TX 15224** bytes |
| 4 | (experiment) driver touching the gadget during iAP2 auth | Optional module parameter that makes bind return `-ENODEV` until userspace releases it. Off by default; did not help. |

**(b) usbcore quirks, set at run time** by appending `<vid>:<pid>:ak` to
`/sys/module/usbcore/parameters/quirks` before the car enumerates: `a` = `USB_QUIRK_STRING_FETCH_255`
(the car's 64-byte string descriptor is sent without a zero-length packet, so a 255-byte fetch hangs ~4 s
then `-71`; never run `lsusb -v` against the car), `k` = `USB_QUIRK_NO_LPM` (the car advertises USB 2 LPM;
with LPM enabled every session died ≈4.3 s after authentication — the "6-second cutoff"; strong
before/after evidence, no controlled A/B).

**(c) Role-switch mechanics on RK3588** (no kernel patch, but board-specific): the `usb_role` class entry
exists but has no `role` attribute on that kernel; the working knob is writing `host` to the dwc3 debugfs
file `/sys/kernel/debug/usb/<controller>/mode`. The Type-C port controller driver (`typec_fusb302`, tcpm)
must be **unbound** first, because the car cycles VBUS for ~220 ms during its own role flip and tcpm
reacts by pushing the role back to device ≈5 s later.

**(d) systemd-networkd files** for any `cdc_ncm` netif: `NamePolicy=kernel`, `MACAddressPolicy=none`,
`Unmanaged=yes` (stop udev renaming the interface mid-bring-up and stop DHCP/privacy addresses/LLMNR on
the car link). Per-interface sysctls: `accept_dad=0`, `dad_transmits=0`, `optimistic_dad=1`,
`accept_ra=0`, `autoconf=0`, `router_solicitations=0`, `addr_gen_mode=0`; neighbour:
`delay_first_probe_time=0`, `retrans_time_ms=100`, `mcast_solicit=100`.

**(e) Ordering fix:** the NCM alt-setting switch landing during the iAP2 handshake stalled an iAP2 bulk-OUT
for 0.4–1.4 s, so iAP2 starts only after the NCM netdev has appeared (poll 10 ms, ≤1.5 s).

### 3.11 Known limitations / open problems listed by the project

- One car only; "other cars will differ in details: timers, required messages, display size".
- Wired only; wireless CarPlay not implemented.
- Needs its own stable power supply; NVMe brown-outs; no clean shutdown (power is cut at ignition-off).
- Software H.264 only.
- **Role-switch latch**: the HU can stop sending the role-switch request (after re-enumerating inside its
  cold-boot decision window, or with a constant USB serial after failures). Mitigation: wait 45 s after
  `configured` before the first re-presentation, then up to 60 s; random-but-persisted serial. Only an HU
  bus reset is proven to clear an already latched car. Marked "pending verification".
- Telephony/alert streams, initial screen sync, screen hand-back with no stream: unverified on the car.
- NowPlaying artwork file-transfer payload layout unverified.
- `nightMode` constant and no `setNightMode`/`limitedUI` from that car.
- Pairing fallback (HomeKit pair-setup PIN `3939`, pair-verify, encrypted RTSP) exists but is only
  bench-tested against an open receiver; the Jaguar never requires it once `et=1` is sent (`et=0` is
  "undefined" and yields RTSP 466).
- The car identifies in iAP2 `0x1D01` which messages it accepts; sending others is a protocol violation
  that this car punished with teardown → gate every outgoing iAP2 message on that list.
- Nothing about Ford / SYNC anywhere in the repository.

---

## 4. catplay

Sources: `catplay/README.md`, `catplay/Cargo.toml`, per-crate `Cargo.toml`, `catplay/Cargo.lock`,
`catplay/usb/catplay_iap2_usb_host/src/carplay_phone_gadget.rs`,
`catplay/usb/catplay_iap2_usb_host/g_iphone/gadget/{configs.h,f_iphone.c,iphone_rs.c,iphone_mod.c}`,
`catplay/usb/catplay_iap2_usb/src/ncm_helper.rs`,
`catplay/carplay/catplay_carplay/src/carplay_tx/transmitter.rs`,
`catplay/carplay/catplay_carplay/src/ctrl/cp_ctrl_server.rs`,
`catplay/carplay/catplay_carplay/src/common/features.rs`.

- **What it is.** "Complete implementation of CarPlay protocol, dual-role (transmitter/receiver) with both
  USB and WiFi/Bluetooth support", from scratch in Rust, shipped as custom Yocto firmware for commercial
  wireless-CarPlay dongles (Carlinkit Mini Ultra and clones; Ingenic X1600, Allwinner V821B/V851S/V553,
  Anyka). Its product ("Carplay2Air") receives CarPlay from a real iPhone wirelessly and **re-transmits it
  to the car over USB as a phone** — that second half is the same role as this project.
- **License:** none. No license file; manifests have no `license` key. The in-tree kernel module files
  have `SPDX-License-Identifier: GPL-2.0` and `MODULE_LICENSE("GPL")`.
- **Maturity:** active (commit 2026-12-17); "Stable" on two dongle ports, "Beta" on four. Only iOS 26+
  tested on the phone side.
- **Head units reported compatible** (README table, with the receiver SDK version each reports):
  Mercedes W213 NTG5.5 (280.33.12.1), Mercedes MBUX NTG6.0 Linux (320.17.3), SEAT Leon TechniSat MIB2 QNX
  (210.81), Audi/Porsche Harman MIB2 QNX (210.81), Mazda 3 Desay SV (320.17.6), Peugeot Continental NAC
  W3/W4, Hyundai Mobis (320.17.3). **No Ford.** The README says some cars do not detect the dongle at all
  and fixing each needs live access to the car.
- **Workspace layout (44 crates):** `core/` (bonjour, csm, hap, iap2_link, mfi, lingo (iAP1), plist +
  macros, reflect, tracing, util), `usb/` (iap2_usb, iap2_usb_gadget = accessory-side gadget via the
  `usb-gadget` crate, **iap2_usb_host = "iPhone role-switch gadget and CarPlay client"**), `async/`
  (own runtime helpers, tokio TCP/UDP), `bluetooth/` (BlueZ over D-Bus, HCI mgmt, RFCOMM),
  `carplay/` (carplay protocol rx+tx, audio, own AAC and Opus codecs, hid, fairplay, ring buffer),
  `c2a/` (the dongle application, framebuffer UI, own intra-only H.264 encoder, JPEG, YUV),
  `catplay_carplay_rx_gadget`, **`catplay_carplay_tx_gadget`**.
- **Third-party crates** (from manifests / lockfile): tokio 1.48–1.49, tokio-util, futures, async-trait,
  bytes, thiserror 2, log, libc (patched git revision), **usb-gadget 0.7.5–0.7.6**, **rusb 0.9.4** +
  libusb1-sys, dbus 0.9 + dbus-tokio + dbus-crossroads (BlueZ), socket2 0.6, if-addrs, macaddr, uuid,
  bitflags, aes 0.8, ctr 0.9, poly1305 0.8, chacha20 0.9, p256 0.13 (ECDSA), openssl 0.10 (optional, in
  hap), sha2, hmac, plist 1.10.1 (optional), openh264 0.9.3 (decoder, optional), opus2/libopus,
  fdk-aac (optional), alac, png, ab_glyph, mimalloc/jemalloc, postcard, exp-golomb.
- **How its phone-side gadget differs from orangecar's.** It does **not** use configfs/FunctionFS for the
  iPhone persona. It ships an out-of-tree kernel module `g_iphone` (with a private copy of libcomposite)
  described as an "iPhone role-switch gadget that works with CarPlay headunits that perform extremely
  deep USB heuristics". Device descriptor there: bcdUSB `0x0210`, VID `0x05AC`, PID `0x12A8`,
  **bcdDevice `0x1602`**, iManufacturer/iProduct/iSerial = 1/2/3, 4 configurations with string indexes
  5–8 (same four names as §3.5), each `bmAttributes` = bus-powered bit + **self-powered**, MaxPower 500.
  It handles the same three vendor requests: `0x40` "Power Capability", `0x51` "Role Switch", `0x53`
  "Capabilities". Role switching is done by writing `host`/`device` to
  `/sys/class/usb_role/<name>-role-switch/role`.
  **Implication (UNCONFIRMED for Ford):** some head units fingerprint the phone's USB descriptors more
  strictly than the Jaguar did; a FunctionFS gadget may not be byte-identical enough (descriptor order,
  BOS, audio class descriptors, string indexes). Plan for a fallback path with a small kernel gadget
  module if the Bronco never sends the role-switch request.
- **Its sender state machine** (names from the status enum): Initial → GadgetStarted → ReceivedEnable →
  ReceivedRoleSwitch → WaitingForAccessory → DetectedAccessory → WaitingForIAp2Session → ConfiguringNcm →
  WaitingForStableMulticast → MulticastStable → CarPlaySession{session id, iface, IPv6 link-local}, or
  NonCarPlaySession (accessory without CarPlay). Constants: restart delay 1000 ms, accessory-detect
  timeout **5000 ms** after the role switch, iAP2 negotiation timeout **8000 ms**. Failure classes
  include "accessory failed to notice our gadget, and all USB reset attempts have been exhausted" and
  "accessory claimed to offer CarPlay NCM interface, but it failed to bind". NCM helper retries at 10 ms
  × 100. It assigns fixed link-local addresses (phone `fe80::1234:5678:9abc:def0/64`).
- **Receiver generations it handles as a sender** (comment block in `carplay_tx/transmitter.rs`):
  1. pre-HomeKit receivers: no `/pair-setup`, no HK-pairing Bonjour feature flag (SDK ~210 era);
  2. receivers that support `/pair-setup` and advertise the flag but allow skipping it (~280 era — the
     Jaguar is in this class);
  3. receivers that **enforce** `/pair-setup`: `SETUP` without it returns 403.
  Its bootstrap: try `SETUP` first with encryption downgraded to none; on failure set "wants pair-setup"
  and restart from pairing; `/auth-setup` (MFi-SAP) is optional and "was never enforced on receiver side";
  if pair-verify ran, streams use ChaCha20 keyed from the shared secret and `et` is omitted.
- **Session initiation.** AirPlay feature bit 37 (`CARPLAY_CONTROL`): the car initiates through iAP2
  `CarPlayStartSession` or by connecting to the phone's `_carplay-ctrl` service. For a head unit without
  the flag, catplay "invites itself" once per session (dials the car directly). Its sender also parses a
  "modern CarPlay handshake" iAP2 message and Wi-Fi configuration messages, and still supports iAP1
  ("lingo") accessories.
- **Known limitations (README):** incomplete GPS sync; incomplete now-playing sync; CarPlay Ultra
  unsupported; iOS reconnect bugs (irrelevant to us); requires an MFi chip (only for its receiver half).
- **Ford SYNC 4:** not mentioned.

---

## 5. Receiver-role and other projects

### 5.1 playport

Sources: `playport/README.md`, `playport/gradle/libs.versions.toml`, file tree.

- **What:** the *car* side of **wireless** CarPlay on a Mac; a Kotlin/JVM (Ktor) server receives the
  phone's encrypted H.264/HEVC + RTP audio and forwards the encoded media over WebSocket to browsers
  (WebCodecs). "Experimental"; validated on macOS with one iPhone; 96 unit tests.
- **License:** GPL v3 (README: "GPL-3.0"); derivative of DiPlay and xcertplay.
- **Layout:** `protocol/` (port of DiPlay's shared module: `airplay/` session, bplist, pairing
  (Srp6a, PairSetup, PairVerify, Tlv8), MfiSapAuthSetup, ScreenStream, AudioStream, HID; `iap2/` wire,
  link engine, CSM framer, messages; `mfi/`; `network/` Bonjour), `server/` (RTSP listener, mDNS,
  WebSocket hub, wireless bootstrap), `web/` (TypeScript client), `macos/bt-bridge` (Swift RFCOMM helper).
- **Dependencies:** Kotlin 2.2.10, Bouncy Castle 1.79, JmDNS 3.6.3, Ktor; Node/Vite for the client.
- **Limitations:** wireless only (no wired USB); macOS only; requires an accessory (MFi) certificate +
  private key that it does not ship and that Apple can revoke; telephony HID indexes unverified.
- **Use to us:** documentation of what a receiver expects (pair-setup PIN `3939`, RTSP paths, `/info`
  keys). Not runnable as a bench peer without accessory key material, and our sender does not need to
  verify the accessory. **Ford:** not mentioned.

### 5.2 DiPlay

Sources: `DiPlay/README.md`, `DiPlay/docs/{COMPATIBILITY,THIRD_PARTY_NOTICES,VALIDATION,RELEASE-NOTES-0.2.18}.md`,
`DiPlay/gradle/libs.versions.toml`.

- **What:** an Android app installed **on the head unit** (BYD DiLink focus) that acts as a wired and
  wireless CarPlay receiver for a real iPhone. Version 0.2.23, "public preview", very active (>1400
  PRs/issues), many per-vehicle integrations (HUD, cluster map, steering keys).
- **License:** GPL v3 (based on xcertplay, GPL-3.0); one UI file AGPL-3.0-only; vendored SpeexDSP (BSD)
  and Concentus (Opus BSD-style); bundled HUD icons under PolyForm Noncommercial.
- **Layout:** Gradle modules `mobile`, `automotive`, `common`, `shared` (protocol + JNI), `samples`.
- **Dependencies:** AGP 9.3.0, Kotlin 2.2.10, Compose BOM 2026.02.01, Bouncy Castle 1.79, JmDNS 3.6.3,
  Media3 1.11.1, ZXing 3.5.3, WorkManager 2.12.0.
- **Head units it runs on:** BYD DiLink 2.0–5.1 (Han, Tang, Tang L), Denza N9, Geely/Lynk & Co (Desay SV,
  Android 11), BOS Mini A1, and by one report a **Ford "SYNC+" head unit (i.MX8, Android 8.1)** where a
  Bluetooth RFCOMM flush had to be worked around (`docs/RELEASE-NOTES-0.2.18.md`). SYNC+ is an
  Android-based unit and is **not** SYNC 4; DiPlay there is the receiver. No information about SYNC 4.
- **Limitations (docs):** not Apple-certified; bundles an accessory identity recovered from third-party
  firmware whose continued acceptance is unresolved; stutter on weak units; Wi-Fi Direct/radio sharing
  issues; many features untested by the maintainer.
- **Use to us:** none for code; its issue history is evidence of how picky real iPhones are, which is the
  *opposite* direction from ours.

### 5.3 carlife-to-carplay ("CarLink Cast")

Sources: `carlife-to-carplay/README.md`, `WORKLIST.md`, `settings.gradle.kts`, module `build.gradle.kts`
files, `core-airplay/src/main/java/com/carplay/sender/{AirPlaySender,MfiController,PhonePairing,RtspWire}.kt`.

- **What:** an Android phone app that pretends to be an iPhone over **wireless CarPlay** (Bluetooth iAP2
  bootstrap, then Wi-Fi) and sends the phone's Baidu CarLife picture/audio to a CarPlay-only head unit.
  No MFi hardware. Version 1.3.45.
- **License:** MIT (text in `LICENSE`).
- **Maturity:** one vehicle (2025 Buick, model code E2LB; main panel 1972×520 with a 1408×476 safe area;
  second "instrument" display 2194×700). Sessions establish; video, audio and touch work; the documented
  open problem is the head unit tearing the session down ≈13.1 s after `RECORD`. Root causes the authors
  identified: (1) declaring an iAP2 session table different from the car's on the Wi-Fi command channel,
  after which the car silently drops control-session messages; (2) not sending `controlPort` in the audio
  `SETUP`, so the car cannot sync RTP↔NTP; (3) sending the full 140-byte NowPlaying update every time
  instead of only changed fields. Fixes for (2) and (3) not yet car-verified.
- **Layout:** `core-iap2` (wire codec, CSM framer, link engine, session, file transfer, RFCOMM
  transport, identification), `core-airplay` (`sender/`: AirPlaySender, RtspWire, SenderNegotiation,
  VideoPackets (128-byte header), SessionModes, HidInput/HidKeys, PhonePairing, MfiController,
  PhoneIapTunnel; `airplay/`: crypto, bplist, SRP-6a, TLV8, NTP clock, control cipher), `adapter-carlife`,
  `app`, `monitor`.
- **Dependencies:** kotlinx-coroutines 1.8.0, Bouncy Castle 1.77, JmDNS 3.6.3, AndroidX.
- **Protocol facts worth carrying over (modern receiver path):**
  - This receiver **requires** HomeKit pair-setup + pair-verify before `SETUP`; headers
    `Content-Type: application/pairing+tlv8`, `X-Apple-HKP` (this code sends `3`; orangecar sends `2`),
    and `X-Apple-PD: 1` on pair-verify only. Skipping pairing made the car reset the session when the
    event port was dialled. Control channel keys: HKDF-SHA512(shared, `"Control-Salt"`,
    `"Control-Write-Encryption-Key"` / `"Control-Read-Encryption-Key"`); every data-stream key derives
    from the pair-verify secret.
  - MFi-SAP (`/auth-setup`) from the sender side: send `0x01 ‖ X25519 public key (32)`; reply =
    32-byte server key ‖ u32-BE length + certificate ‖ u32-BE length + signature sealed with AES-128-CTR
    (key/IV = first 16 bytes of SHA-1("AES-KEY" ‖ shared) / SHA-1("AES-IV" ‖ shared)); the signature
    covers server key ‖ client key.
  - Sender identity strings match orangecar's: `sourceVersion "566.25.21"`,
    `User-Agent: AirPlay/566.25.21`, `osBuildVersion "19A404"`.
  - Audio format bit table (mask → format): `0x20` PCM16k/2, `0x40` PCM24k/1, `0x80` PCM24k/2,
    `0x400` PCM44.1k/1, `0x800` PCM44.1k/2, `0x4000` PCM48k/1, `0x8000` PCM48k/2,
    `0x400000` AAC-LC44.1k/2, `0x800000` AAC-LC48k/2, `0x20000000` OPUS24k/1, `0x40000000` OPUS48k/1.
    (Note: orangecar's prose assigns 24 kHz mono to "bit 6" = `0x40`, consistent with this table.)
  - Always send `controlPort` in the audio `SETUP`.
  - The sender's iAP2 SYN session table must match what the car declared.
- **Ford SYNC 4:** not mentioned. SYNC 4 supports wireless CarPlay and is therefore likely a "modern"
  receiver closer to this Buick than to the Jaguar — **UNCONFIRMED**.

### 5.4 tesla-carplay

Sources: `tesla-carplay/README.md`, `package.json`, `tesla-doc.md`.

- **What:** ~165 lines of Node.js on a Raspberry Pi that drives a **Carlinkit CPC200 USB dongle** through
  the `node-carplay` library, serves the dongle's H.264 over WebSocket to the Tesla browser, sends touch
  back, and routes audio to the car over Bluetooth A2DP (bluez-alsa). The Pi is a Wi-Fi AP with a 4G stick.
- **License:** BSD-3-Clause-style text, © 2022 Marc Dubois. **Maturity:** hobby, v0.4, last commit 2025-07.
- **Dependencies:** `bluez` ^0.4.5, `node-carplay` ^2.0.9, `ws` ^8.2.3; hostapd, udhcpd, iptables, ffmpeg.
- **Limitations (README):** no Siri, no call audio/microphone, no steering-wheel control.
- **Use to us:** none for the protocol (the dongle does all CarPlay work, and in the receiver role).
  Only overlap: BlueZ configuration notes for a Pi acting as a Bluetooth audio endpoint. **Ford:** none.

---

## 6. Cross-reference facts that the implementation specs should agree on

| Topic | orangecar (Jaguar, legacy 280.x) | catplay | carlife-to-carplay (Buick 2025, wireless) | Spec consequence |
|---|---|---|---|---|
| Phone USB identity | `05AC:12A8`, bcdDevice `0x1001`, bcdUSB `0x0200` (kernel emits `0x0210`+BOS) | `05AC:12A8`, bcdDevice `0x1602`, bcdUSB `0x0210`, self-powered bit set | n/a | Make bcdDevice, bcdUSB, bmAttributes, serial format configurable |
| Vendor requests | `C0/53` → `01 00 00 00`; `40/40` ACK; `40/51` wValue 1 = go host, wValue 0 = stay device | same three request codes (`0x40`, `0x51`, `0x53`) | n/a | Agreed |
| Role switch knob | dwc3 debugfs `mode` | `/sys/class/usb_role/*-role-switch/role` | n/a | Pi 5: see §7.2 |
| Who dials AirPlay | sender dials `[car fe80]:7000`; car never dials `_carplay-ctrl` (feature bit 37 clear) | honours bit 37: wait for car's invite if set, else self-invite | car-initiated via iAP2 over BT | Implement both: advertise `_carplay-ctrl._tcp` + listen on 7100 **and** be able to dial directly |
| Pairing | none (`et=1`), HomeKit fallback on 4xx | 3 receiver classes; SETUP first, pair on failure | mandatory pair-setup/verify, encrypted RTSP | Implement HomeKit pair-setup (PIN `3939`) + pair-verify + encrypted control from day one; expect SYNC 4 to need it (UNCONFIRMED) |
| FairPlay (`/fp-setup`) from sender | never used | not used by tx | not used | Do not implement |
| Screen packet | 128-byte LE header, AVCC payload, `avcC` config packet | same (orangecar checked it against catplay) | "128 字节头" VideoPackets | Agreed |
| Stream cipher | AES-128-CTR (unpaired) / ChaCha20-Poly1305 (paired) | AES or ChaCha by bootstrap result | ChaCha (paired) | Implement both |
| Audio | PCM 48k/16/2 BE over RTP/UDP, 352 frames/packet | own AAC/Opus codecs available | prefers AAC-LC (type 102), PCM fallback | Start with PCM bit `0x8000`; keep codec abstraction |
| iAP2 link | car sends SYN; reply copies car's payload, max-outstanding `0x7F`, max-len `0xFFFF`; ACK-only packets carry `seq-1` | (same ACK rule confirmed by orangecar) | session table must equal the car's | Echo the car's session table exactly |

---

## 7. Porting orangecar's architecture to the Raspberry Pi 5

Facts about the Pi 5 below come from the Raspberry Pi kernel tree (`raspberrypi/linux`, branch
`rpi-6.12.y`: `arch/arm64/boot/dts/broadcom/bcm2712*.dts*`, `arch/arm/boot/dts/overlays/dwc2-overlay.dts`,
`drivers/usb/dwc2/{drd.c,debugfs.c,Makefile,Kconfig}`, `arch/arm64/configs/bcm2712_defconfig`) and
Raspberry Pi's OTG and USB-PD white papers. Raspberry Pi OS Trixie launched on a 6.12 kernel and is
reported to have moved to 6.18 during 2026; **re-check every kernel fact on the installed kernel**.

### 7.1 What carries over unchanged

Phase structure, one-attempt-per-process supervision, gadget identity and four configurations, ep0
vendor-request handling, iAP2 device-role stack, NCM bring-up sysctls, RTSP/CarPlay session, stream
formats, HID-descriptor-driven input, "never back-feed VBUS", power-cut hardening of the filesystem,
per-attempt logging. The A76 cores are the same generation as the RK3588's big cores, so the software
encode cost figures transfer roughly (the Pi 5 has four of them at 2.4 GHz and no little cores).

### 7.2 USB controller: dwc2 instead of dwc3

| Aspect | RK3588 (orangecar) | Raspberry Pi 5 | Required change |
|---|---|---|---|
| Controller on the USB-C data pins | dwc3 `fc000000.usb`, `dr_mode="otg"` out of the box | Synopsys **dwc2** inside BCM2712: DT node `usb@480000` (label `usb`), `compatible = "brcm,bcm2835-usb"`, `status = "disabled"` by default. The four USB-A ports hang off RP1's separate xHCI and are host-only. | Add `dtoverlay=dwc2,dr_mode=otg` to `/boot/firmware/config.txt`. Overlay defaults: `dr_mode="otg"`, `g-rx-fifo-size=558`, `g-np-tx-fifo-size=32`, `g-tx-fifo-size = 512 512 512 512 512 256 256`. |
| UDC name | first entry of `/sys/class/udc` | first entry of `/sys/class/udc`; expected to be `1000480000.usb` (**UNCONFIRMED**) | Discover at run time; filter host-side device discovery to this controller's sysfs subtree, not RP1's buses |
| Kernel config | Armbian | `CONFIG_USB_DWC2=y` (dual-role is the Kconfig default when host+gadget are enabled), `CONFIG_USB_GADGET=y`, `CONFIG_USB_CONFIGFS=m` with `F_FS`, `F_UAC1`, `F_HID`, `NCM` enabled, `CONFIG_USB_NET_CDC_NCM=m`, `CONFIG_USB_USBNET=y`, `CONFIG_INPUT_UINPUT=m`, `CONFIG_USB_MON=m`, DMA-BUF heaps (system + CMA) `=y` | Load `libcomposite`, `usb_f_fs`, `usb_f_uac1`, `uinput`, `cdc_ncm` explicitly at boot |
| Run-time role switch | write `host` to dwc3 debugfs `mode` | dwc2's debugfs has **no writable mode file** (only `state`, `testmode`, `fifo`, `params`, `hw_params`, read-only `dr_mode`, `regdump`, per-endpoint files). dwc2 registers a `usb_role_switch` with user-space control enabled **only if the DT node has the `usb-role-switch` property**; the stock overlay does not set it. | Ship a small custom overlay that sets, on `&usb`: `dr_mode = "otg"; usb-role-switch; role-switch-default-mode = "peripheral";` then write `host` / `device` to `/sys/class/usb_role/<udc>-role-switch/role`. The driver then forces A-/B-session-valid overrides and the core mode. Requires `CONFIG_USB_ROLE_SWITCH` in the kernel: **UNCONFIRMED** (not listed explicitly in the defconfig; check `/sys/class/usb_role` exists). |
| Fallbacks if the role class is unavailable | — | — | (1) unbind `/sys/bus/platform/drivers/dwc2`, apply a run-time overlay with `dr_mode=host`, re-bind (latency **UNCONFIRMED**; must fit inside the car's wait — the Jaguar enumerated 0.55–1.1 s after the switch and catplay allows itself 5 s); (2) a tiny out-of-tree module that calls the role-switch API (catplay's approach); (3) OTG HNP, which a commercial dongle uses with a 10 ms delay (UNCONFIRMED on dwc2/BCM2712). |
| Type-C policy driver | must unbind `typec_fusb302` (tcpm reverts the role on the car's VBUS cycle) | No tcpm driver owns the Pi 5 USB-C CC pins under Linux (PD is negotiated by firmware/PMIC) — **UNCONFIRMED** | No unbind step. Still verify 10 s after the switch that the controller is in host mode. With role-switch overrides active, dwc2 ignores VBUS-valid changes for session purposes, but see §7.5 for the *power* effect of a VBUS dip. |
| VBUS in host mode | board regulator kept off; car supplies VBUS | The Pi 5 USB-C port is a power *sink*; it cannot source VBUS there. This matches the CarPlay arrangement (car keeps supplying VBUS after the role flip). | None; never enable any 5 V back-feed path |
| Endpoint budget | dwc3, plentiful | 7 dedicated TX FIFOs in the overlay; the largest configuration (4) needs 4 IN + 3 OUT endpoints, configuration 2 needs UAC1 + 1 interrupt IN | Expected to fit; verify the gadget binds with all four configurations (**UNCONFIRMED**) |
| Host-side quirks | `8086:9999:ak` | same mechanism (`usbcore` parameter) | Use the Ford gadget's VID:PID (unknown until first enumeration); apply `ak` by default for whatever device appears on the dwc2 bus, since both problems belong to the HU's gadget stack |

Sequence to preserve when switching (from orangecar): ACK `40 51` first; close all ep0 descriptors,
unbind the UDC, remove configs, unmount FunctionFS; wait 10 ms; write the usbcore quirk; switch role;
verify after 300 ms; poll every 25 ms for the car's device; set `power/control=on`; claim iAP2 and answer
the detect/SYN immediately. On any failure restore `device` role before the next attempt.

### 7.3 `cdc_ncm` on the Pi 5

The stock module exists (`CONFIG_USB_NET_CDC_NCM=m`). Whether Ford's gadget needs any of the three
orangecar fixes (non-hex MAC string, 220 ms delay before the alt-setting switch, NTB 12288/15224) is
**UNCONFIRMED**. Two implementation options the spec should allow:

- **A. Patched out-of-tree `cdc_ncm`** built against Raspberry Pi kernel headers, as orangecar does.
  Must be rebuilt on every kernel update; `rpi-update`/apt kernel upgrades will silently replace it.
- **B. User-space CDC-NCM host** over the same USB handle that carries iAP2 (class requests
  `GET_NTB_PARAMETERS` / `SET_NTB_INPUT_SIZE`, `SET_INTERFACE` on the data interface at a time the
  sender chooses, NTB16 framing on the bulk pair) bridged to a TUN/TAP interface. This removes the
  kernel patch, gives exact control of the timing relative to the iAP2 handshake (orangecar's stall in
  §3.10(e)), and makes the MAC irrelevant. Cost: an extra copy for ≤ ~10 Mbit/s of traffic. Not done
  by any reference — **design proposal, UNCONFIRMED**. If chosen, detach the kernel driver from the two
  CDC interfaces when claiming them.

Either way keep orangecar's networkd `.link`/`.network` exclusions and sysctls (§3.10(d)); on Raspberry
Pi OS the network manager is NetworkManager, so additionally mark the interface unmanaged there
(**UNCONFIRMED** exact mechanism: a `[keyfile] unmanaged-devices=driver:cdc_ncm` entry).

### 7.4 Video: no hardware H.264 encoder

BCM2712 has only an HEVC *decoder* block (`codec@800000`, `brcm,bcm2712-hevc-dec`); there is no hardware
H.264 encoder on the Pi 5, so the encoder is software, as on the RK3588.

- Target stream: H.264 constrained-baseline/baseline, no B-frames, GOP 15, repeat SPS/PPS on IDR,
  ~3 Mbit/s CBR-like, frame rate 25–30, size = whatever `/info` reports.
- Budget: orangecar measured 0.5–0.8 A76 core for 1200×512 (0.61 MP) at 25 fps with x264 `superfast`.
  Linear scaling to a hypothetical 1920×720 (1.38 MP) at 30 fps gives ≈1.4–2.2 cores — **estimate,
  UNCONFIRMED**; the SYNC 4 CarPlay canvas size is unknown until `/info` is read from the car.
- Encoder options: (1) in-process OpenH264 via the `openh264` crate (BSD-2 source, no child process,
  constrained baseline only, slower than x264 at equal quality); (2) `ffmpeg`/libx264 child process fed
  raw frames on stdin (the proven orangecar arrangement; x264 is GPL); (3) GStreamer pipeline
  (`appsrc ! x264enc ! appsink`). Specify an `Encoder` trait with "force IDR now" and "set bitrate"
  operations so the choice is swappable. HEVC is listed by references as possible but untested.
- Render/capture: the Pi 5 GPU is V3D 7.1 (Mesa `v3d`, GLES 3.1), exposed as a render node; the DRM card
  numbering on Pi 5 is not stable, so select the render node by driver name rather than
  `/dev/dri/renderD128`. Raspberry Pi OS Trixie's desktop compositor is labwc (wlroots), so the
  `wlr-screencopy` + headless-wlroots approach is native to the platform. Whether V3D can import a
  linear DMA-BUF from `/dev/dma_heap/system` for screencopy (orangecar's cheap path) is **UNCONFIRMED**;
  keep the `wl_shm` path and measure. Because this project renders *its own* launcher, a design that
  draws the native UI off-screen and hands frames straight to the encoder (no compositor, no capture) is
  cheaper; a compositor is only needed for embedded web content (YouTube, web apps).
- Thermal/power: sustained software encode plus a browser on a Pi 5 requires the active cooler, and
  raises the 5 V current well above idle (see §7.5).

### 7.5 Power from the car's USB port (highest-risk item)

Requirement: one cable from the Bronco's CarPlay data port into the Pi 5's USB-C port carries power and
data. Evidence against it "just working":

1. Raspberry Pi specifies **5 V / 5 A** (USB-PD) for the Pi 5; with a 5 V / 3 A source the firmware limits
   total downstream USB current to 600 mA; anything below 3 A is outside the documented envelope, though
   the board generally boots. A car USB data port is not a PD source. What the Bronco's port delivers is
   **UNCONFIRMED**; typical data ports provide 0.5–1.5 A (USB-A) or up to 3 A (USB-C). The Jaguar told
   its "phone" via iAP2 that 2100 mA was available and sent the Apple 500/1000 mA charging request.
2. orangecar: on the car's own USB-C port its board browned out repeatedly; the authors recommend never
   powering from the CarPlay port (`docs/hardware.md` "Power").
3. **The car interrupted VBUS for about 220 ms during the role switch** on the Jaguar
   (`docs/protocol.md` §2.1; comment in `carplay/src/host/role_switch.rs`). catplay's accessory-side code notes the mirror fact: a
   real iPhone acting as USB host never supplies VBUS to a CarPlay head unit
   (`catplay/usb/catplay_iap2_usb_gadget/src/accessory_gadget.rs`), i.e. the car owns VBUS in both
   phases and is free to interrupt it. A phone rides
   through this on its battery. A Pi 5 fed only from VBUS would reset in the middle of the handshake.
   Whether SYNC 4 does the same is **UNCONFIRMED**.
4. Power also disappears without warning at ignition-off (and possibly during engine crank).

Consequences for the specification:

- The software must tolerate abrupt power loss (read-only or overlay root, or ext4 `commit=5` +
  `fsck.repair=yes`, atomic temp+fsync+rename for state, short journald sync interval).
- The hardware design needs **energy hold-up between the cable and the Pi** (supercapacitor/UPS stage
  sized for at least several hundred ms at peak draw, ideally for a clean shutdown) *or* the single-cable
  requirement must be relaxed to "data from the CarPlay port, 5 V from a dedicated 12 V→5 V/5 A
  converter" with the cable's VBUS not connected to the Pi's 5 V rail. The first thing to measure on the
  Bronco, before any software work, is VBUS voltage/current capability and whether VBUS dips at the
  `40 51` role switch (a USB power meter with logging, plus an iPhone, is enough).
- To stay inside a small budget: cap CPU frequency during attempts (orangecar capped the A76s at
  1.8 GHz), run 20–25 fps, avoid USB-powered peripherals on the Pi's USB-A ports, boot from SD or a
  low-power NVMe, and report truthful values in the iAP2 power messages (orangecar answers the car's
  power subscription with max current 1000 mA + "will charge").
- A Pi 5 that sees a non-PD supply warns and restricts USB boot/downstream current unless
  `usb_max_current_enable=1` / `PSU_MAX_CURRENT` is set; do not set these to claim 5 A from a car port.

### 7.6 Audio, Bluetooth, Wi-Fi, clock

- **Audio server.** Raspberry Pi OS (Bookworm onward) uses PipeWire/WirePlumber with the PulseAudio
  compatibility daemon. Replace orangecar's `parec` child with a native PipeWire capture stream on the
  monitor of a dedicated null sink ("CarPlay out") that is made the default sink; expose the car
  microphone as a PipeWire virtual source. Resample to the negotiated car format in-process.
- **Bluetooth.** The Pi 5 has on-board Bluetooth 5.0 (CYW43455), so no dongle and none of orangecar's
  dongle/hub workarounds. HFP with the iPhone as audio gateway and the Pi as hands-free unit is **not in
  any reference** (orangecar's calls go through a 4G modem; it states Bluetooth/HFP state is not required
  for a wired session). HFP-HF on Linux needs either oFono or PipeWire's native HFP backend in the
  hands-free role, plus SCO audio routing into the CarPlay telephony stream — **design work, UNCONFIRMED**.
  Open question for the telephony spec: whether SYNC 4 keeps its own Bluetooth HFP link to the owner's
  real iPhone alive while a CarPlay session from a *different* "iPhone" (the Pi) is active; if it does,
  calls could stay on the car's native hands-free path with no HFP on the Pi at all (**UNCONFIRMED**).
- **Wi-Fi.** On-board dual-band client to the car's Starlink router. Keep it entirely off the CarPlay
  start path (orangecar's rule: nothing network-related may gate the sender). Prefer 5 GHz to reduce
  coexistence problems with Bluetooth on the shared combo chip.
- **Clock.** The Pi 5 has an RTC (battery optional); orangecar's RTC-disable hack does not apply. Keep
  "set time from the car's `$GPRMC` when NTP is unsynchronised" as a fallback.
- **Boot budget.** orangecar reaches its first attempt ≈9.5 s after power-on and the gadget is visible at
  ≈11.5 s; the Jaguar's cold-start role switch came 22–27 s after car power-on. The Pi 5 must likewise
  present the gadget before the head unit finishes booting and must **not** re-enumerate during the
  head unit's decision window (wait ≥45 s before re-presenting). Pi 5 boot time to user space and SYNC 4
  timing are **UNCONFIRMED**.

### 7.7 Things in orangecar that should *not* be copied

- RK3588-specific paths (`fc000000.usb`, fusb302, HYM8563 RTC, NVMe power-state service, udev CPU quota
  tuned for that board's supply sag).
- Shelling out to `ip`, `resolvectl`, `avahi-browse`, `parec`, `wlr-randr`: use netlink, an in-process
  mDNS responder/browser and native PipeWire/Wayland clients for determinism and start-up time.
- FairPlay tables and the Apple-TV-style mirroring path (unused even there).
- Android Auto experiments.

---

## 8. Ford SYNC 4: what the references say

**Nothing.** A case-insensitive search of all six checkouts for `ford`, `sync 4`, `sync4`, `bronco`
finds only DiPlay's Ford **SYNC+** (Android head unit) notes described in §5.2.

Therefore every head-unit-specific number in this document (role-switch timing, the VBUS cycle, USB
VID:PID after the switch, the NCM quirks, LPM cutoff, `et=1` sufficiency, feature bits, display size,
HID layouts, audio formats, list of accepted iAP2 messages) is a Jaguar/Buick/other-car observation and
is **UNCONFIRMED for the 2022 Bronco**. General expectations, all UNCONFIRMED:

- SYNC 4 supports wired and wireless CarPlay, so its receiver SDK is newer than the Jaguar's 280.x and
  it is likely to enforce HomeKit pairing (catplay class 3), to set AirPlay feature bit 37 (car-initiated
  session via iAP2 `CarPlayStartSession` or `_carplay-ctrl`), and to offer AAC/Opus audio formats.
- It may support a second (cluster) display and night-mode / limited-UI commands that the Jaguar lacks.
- It may fingerprint the USB descriptors more strictly (catplay's "deep USB heuristics" remark).

First-contact data to capture on the Bronco, in order (adapted from orangecar's vehicle-report
template): which configuration the car selects; the vendor requests and their timing; time from car
power-on to `40 51`; VBUS behaviour around the switch; the car's VID:PID, strings and interface list as a
USB device; the car's iAP2 SYN payload; its `0x1D01` identification lists (params `0x0006`/`0x0007`);
its `_airplay._tcp` TXT record (`srcvers`, `features`, `flags`); status of an unpaired `SETUP /setup`;
the full `/info` dump (displays, hidDevices, audioFormats, modes, `keepAliveSendStatsAsBody`).

---

## 9. Recommended Rust crates

Versions are the newest stable releases listed by the crates.io API on 2026-12-23 (date in parentheses =
last publish). "Ref" = which reference used the crate (and at what version) if any.

### 9.1 Runtime and plumbing

| Purpose | Crate | Version | Notes |
|---|---|---|---|
| Async runtime | `tokio` | 1.55.0 (2026-12-20) | Ref: orangecar `1` full; catplay 1.48. Use multi-thread runtime; dedicated OS threads for the FunctionFS ep0 poll loop, PipeWire loop and encoder |
| Codec/framing helpers | `tokio-util` | 0.7.20 | |
| Byte buffers | `bytes` | 1.12.2 | |
| Errors | `thiserror` 2.0.24, `anyhow` 1.0.105 | | |
| Logging | `tracing` 0.1.45, `tracing-subscriber` 0.3.24 | | |
| CLI / config | `clap` 4.6.10, `serde` 1.0.230 | | |
| UUIDs | `uuid` | 1.30.0 | session UUIDs (uppercase strings) |
| Randomness | `rand` 0.10.5, `getrandom` 0.4.4 | | check trait compatibility with the dalek crates |
| Syscalls | `rustix` 1.1.7 or `nix` 0.32.0, `libc` 0.2.192 | | Ref: orangecar nix 0.29 |
| Sockets (multicast, `SO_REUSEPORT`, `SO_BINDTODEVICE`, scope ids) | `socket2` | 0.6.7 | Ref: orangecar, catplay |
| Netlink (link up, addresses, neighbour table) | `rtnetlink` 0.24.0 (+ `netlink-packet-route` 0.34.0) | | replaces shelling to `ip` |
| udev hot-plug | `tokio-udev` 0.10.1 / `udev` 0.9.3 | | optional; polling sysfs every 25 ms is what orangecar does |
| mmap | `memmap2` | 0.9.12 | shm capture buffers |

### 9.2 USB

| Purpose | Crate | Version | Notes |
|---|---|---|---|
| Gadget via configfs + FunctionFS | `usb-gadget` | 1.3.0 (2026-10-14) | Ref: catplay 0.7.5 (accessory side). Its custom-function builder exposes `all_ctrl_recipient`, `config0_setup`, a pre-mounted-FunctionFS mode and `ffs_no_init`; it has UAC1/UAC2, HID and "other" function modules. Whether it can express **four configurations each with its own FunctionFS instance plus `f_uac1` in configuration 2** exactly as §3.5 requires is **UNCONFIRMED** — fall back to hand-written configfs + FunctionFS I/O with `rustix`/`nix` (orangecar's approach) if not. |
| USB host (iAP2 bulk pipe, descriptors, claim/detach, clear-halt) | `nusb` | 0.2.10 (2026-12-22) | Ref: orangecar 0.2.5 with `tokio` feature. Pure Rust, usbfs. Do not issue string-descriptor reads against the car (§3.10(b)). |
| (alternative) libusb binding | `rusb` | 0.9.4 (2024-04-27) | Ref: catplay. Stale; not recommended |
| TUN/TAP for option B in §7.3 | `tun` 0.8.17 or `tokio-tun` 1.0.0 | | only if the user-space NCM design is chosen |

### 9.3 Discovery, plist, crypto

| Purpose | Crate | Version | Notes |
|---|---|---|---|
| mDNS browse (`_airplay._tcp`) | `mdns-sd` | 0.23.1 (2026-12-18) | Fallback only; primary path is dialling the car's link-local address from the neighbour table |
| mDNS responder for `_carplay-ctrl._tcp` | hand-written on `socket2`; optionally `hickory-proto` 0.26.4 for DNS encoding | | orangecar found a generic responder insufficient (needs NSEC records, reverse PTR, TTL 4500 s, authoritative answers without probing, re-announce every 2 s) and wrote a raw one. catplay and orangecar both hand-roll. |
| Binary plist | `plist` | 1.11.0 (2026-12-20) | Ref: orangecar 1.7, catplay 1.10.1 (optional; catplay otherwise uses its own). Accept integers sent as decimal/hex **strings** in `/info`. |
| X25519 | `x25519-dalek` | 3.0.0 (2026-07-06) | Ref: orangecar 2 (`static_secrets`) |
| Ed25519 | `ed25519-dalek` | 3.0.0 (2026-07-06) | |
| Curve arithmetic | `curve25519-dalek` | 5.1.0 | transitive |
| ChaCha20-Poly1305 | `chacha20poly1305` | 0.11.0 (2026-08-05) | nonce = 4 zero bytes ‖ LE64 counter (12 bytes) |
| AES | `aes` 0.9.4 + `ctr` 0.10.1 | | AES-128-CTR with 128-bit big-endian counter for the unpaired screen stream; MFi-SAP unsealing |
| HKDF | `hkdf` | 0.13.0 | with SHA-512 |
| Hashes | `sha2` 0.11.3, `sha1` 0.11.0 | | SHA-512 for stream keys/HKDF/SRP; SHA-1 only for MFi-SAP key derivation |
| SRP-6a | `srp` 0.6.0 **or** hand-rolled on `num-bigint` 0.5.1 / `crypto-bigint` 0.7.12 | | HomeKit pair-setup uses the RFC 5054 3072-bit group, g=5, SHA-512, user `Pair-Setup`. orangecar hand-rolled it on `num-bigint`, noting in its manifest that Apple's HAP SRP is "not the `srp` crate's flavour"; compatibility of `srp` 0.6.0 is **UNCONFIRMED** — verify against a known-good vector before relying on it |
| Constant-time / wiping | `subtle` 2.6.1, `zeroize` 1.9.2 | | |
| TLV8 | hand-written | | no maintained crate found on crates.io; the format is trivial (type, length ≤255, fragments concatenated) |
| ECDSA P-256 (only if the car's MFi certificate/signature is ever verified) | `p256` | 0.14.0 | optional; references accept blindly |

Version-set caution: `aes 0.9` / `ctr 0.10` / `sha2 0.11` / `hkdf 0.13` / `chacha20poly1305 0.11` and the
dalek 3.x crates belong to the newer RustCrypto trait generation; orangecar and catplay are on the
previous one (`aes 0.8`, `ctr 0.9`, `sha2 0.10`, `hkdf 0.12`, `chacha20poly1305 0.10`, dalek 2). Pick one
generation for the whole workspace; mutual compatibility of the exact versions above is **UNCONFIRMED**
until `cargo build` resolves them.

### 9.4 Media

| Purpose | Crate | Version | Notes |
|---|---|---|---|
| H.264 encode, in-process | `openh264` (+ `openh264-sys2`) | 0.9.10 (2026-11-10) | Ref: catplay 0.9.3 (decoder). Constrained baseline; builds the Cisco source by default |
| H.264 encode via FFmpeg libs | `ffmpeg-next` | 9.1.0 (2026-11-11) | libx264 through libavcodec; links system FFmpeg; alternatively spawn the `ffmpeg` binary as orangecar does (no crate) |
| H.264 encode via GStreamer | `gstreamer` 0.25.4, `gstreamer-app` 0.25.2 | | |
| (not recommended) | `x264` | 0.5.0 (2022-12-04) | unmaintained binding |
| RGB→I420 conversion | `yuv` 0.8.23 or `dcv-color-primitives` 1.0.0 | | NEON-accelerated; needed for any in-process encoder |
| Audio I/O (PipeWire) | `pipewire` 0.10.1 (+ `libspa` 0.10.1) | (2026-08-19) | needs libpipewire-0.3 headers and libclang at build time; its main loop is not a tokio reactor — run it on its own thread and bridge with channels |
| Resampling | `rubato` | 5.1.1 | SCO 8/16 kHz ↔ CarPlay telephony rate; media to 48 kHz |
| (fallback) PulseAudio protocol | `libpulse-binding` | 2.30.1 | works against pipewire-pulse |
| Opus / AAC (only if a non-PCM format is negotiated) | `opus` 0.4.0 | | AAC-LC encoding has no pure-Rust option; would need FDK-AAC or FFmpeg |

### 9.5 Display, capture, input

| Purpose | Crate | Version | Notes |
|---|---|---|---|
| Wayland client | `wayland-client` | 0.31.15 | Ref: orangecar 0.31 |
| Core/staging protocols (linux-dmabuf, ext-image-copy-capture) | `wayland-protocols` | 0.32.13 | enable `client` (+ `staging`) features |
| wlroots protocols (`wlr-screencopy`, virtual pointer, output management) | `wayland-protocols-wlr` | 0.3.12 | Ref: orangecar 0.3 |
| Virtual keyboard protocol | `wayland-protocols-misc` | 0.3.12 | for the on-screen keyboard → focused app path |
| Client toolkit (optional) | `smithay-client-toolkit` | 0.21.1 | |
| Own compositor (optional alternative to cage/labwc) | `smithay` | 0.7.1 | only if the project embeds the compositor |
| DRM / GBM (dmabuf allocation) | `drm` 0.15.0, `gbm` 0.18.0 | | |
| Touch/key injection through uinput | `evdev` 0.13.2 (has a virtual-device builder) or `input-linux` 0.7.1 | | create a direct-touch device (`INPUT_PROP_DIRECT`, `ABS_MT_*`) sized to the stream; the headless compositor must be started with libinput enabled for it |
| HID report-descriptor parsing (car's `hidDevices`) | `hidparser` 2.0.0 or `hidreport` 0.6.0 | | suitability **UNCONFIRMED**; references hand-write a small parser |
| Native UI toolkits that can render off-screen | `slint` 1.19.1, `egui` 0.38.1 (+ `wgpu` 31.0.1), `iced` 0.14.0 | | choice belongs to the UI spec |

### 9.6 Bluetooth

| Purpose | Crate | Version | Notes |
|---|---|---|---|
| BlueZ (adapter, pairing agent, profile registration, RFCOMM, SCO sockets) | `bluer` | 0.17.4 (2025-06-06) | tokio-based official BlueZ binding; no HFP state machine included — AT-command handling for the hands-free role must be written, or delegated to oFono / PipeWire's HFP backend |
| D-Bus (oFono, WirePlumber/PipeWire telephony, NetworkManager) | `zbus` | 6.8.0 (2026-12-19) | pure Rust, tokio-compatible. Ref: catplay uses `dbus` 0.9 + `dbus-tokio` |

---

## 10. UNCONFIRMED register (items other specs must not treat as facts)

1. Everything about the 2022 Bronco / SYNC 4: role-switch behaviour and timing, VBUS cycling, port current,
   USB identity as a device, need for the NCM patch, LPM quirk, pairing requirement, feature bits,
   screen size, HID layouts, audio formats, accepted iAP2 messages.
2. Pi 5: UDC name; presence of `CONFIG_USB_ROLE_SWITCH`; that a `usb-role-switch` overlay yields a working
   device→host flip on BCM2712's dwc2 with VBUS supplied by the peer; latency of the unbind/rebind
   fallback; endpoint/FIFO sufficiency for the four-configuration gadget; absence of a Linux Type-C
   policy driver on the USB-C port; V3D DMA-BUF screencopy path; software-encode CPU cost at the Ford
   canvas size; behaviour on sub-3 A, non-PD supplies; boot time.
3. Whether a FunctionFS-based iPhone persona passes SYNC 4's USB checks (catplay uses a kernel gadget).
4. `usb-gadget` crate expressiveness for the four-configuration layout; `srp` crate compatibility with
   HomeKit SRP; mutual compatibility of the newest RustCrypto/dalek versions; `hidparser`/`hidreport` fit.
5. The user-space CDC-NCM design (§7.3 B) — proposal only.
6. HFP hands-free on the Pi and its bridging into the CarPlay telephony stream — no reference covers it.
7. orangecar's own open items: telephony/alert streams on a real car, initial screen sync, the 45 s
   re-presentation grace, NowPlaying artwork transfer, causality of the no-LPM quirk.
