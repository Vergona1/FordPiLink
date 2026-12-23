# 03 — The CarPlay (AirPlay) session, phone side

Scope: everything that happens after the iAP2 link (spec 02) reports "identified and authenticated" and a
USB network link to the car exists: IP setup, service discovery, the RTSP-like control channel, pairing and
encryption, stream setup, video and audio wire formats, input from the car, modes/resources, keepalives
and teardown.

Role names used here:

- **Phone / controller / sender / "we"**: the Raspberry Pi 5 pretending to be an iPhone.
- **Car / accessory / receiver / head unit (HU)**: the Ford SYNC 4 unit.

Conventions:

- Multi-byte integers are big-endian unless marked LE.
- "bplist" means an Apple binary property list (`bplist00`). Keys are case-sensitive strings.
- **UNCONFIRMED** marks anything inferred, seen in only one reference, or not proven on a real car.
  **UNCONFIRMED-FORD** marks things that are known for other cars but have never been observed on a
  SYNC 4 unit. No reference project has tested a Ford. Every per-car value must be read at runtime and
  logged on first contact.
- Source citations are paths under the read-only reference checkout
  (`orangecar/…`, `catplay/…`, `carlife-to-carplay/…`, `playport/…`). They say where a fact was learned.
  Implementers must write new code from this document and must not copy from those trees
  (`catplay` has no licence file at all).

Sources in one line each:

- `orangecar/docs/protocol.md` and `orangecar/carplay/src/airplay/carplay_session.rs`: Rust sender, proven
  daily on one Jaguar (legacy receiver, `srcvers` 280.33.12.1). The only reference with a long-running
  wired session from a Linux board.
- `catplay/carplay/catplay_carplay/src/**`: complete sender + receiver in Rust, tested against about 8
  head-unit families (SDK 210.81 to 320.17.x). Best source for message schemas.
- `carlife-to-carplay/core-airplay/src/main/java/com/carplay/sender/*.kt`: Kotlin sender for a
  wireless, pairing-enforcing head unit (Buick). Best source for the paired (ChaCha) path.
- `playport/protocol/src/main/java/com/shilapi/xcertplay/airplay/*.kt`: the car side. Shows what a
  receiver expects and what a real iPhone sends.

---

## 1. Summary of the whole session

```
 PHONE (Pi)                                                   CAR
 ───────────────────────────────────────────────────────────────────────────────
 [iAP2 authenticated; USB CDC-NCM netif up]
 IPv6 link-local on NCM netif (no DAD)
 mDNS: announce _carplay-ctrl._tcp  ───────────►   (browses it)
                                    ◄───────────   mDNS: _airplay._tcp (port, TXT)
 start trigger: one of
   a) iAP2 CarPlayStartSession 0x4301 (car → phone; gives fe80 addr + port)
   b) HTTP GET /ctrl-int/1/connect on our ctrl port (car → phone)
   c) self-start when the car's features lack bit 37
 bind UDP timing socket, answer 0xD2 pings
 TCP connect [car fe80%if]:port     ───────────►   AirPlay receiver (RTSP)
 (optional) POST /pair-setup, POST /pair-verify → control channel encrypted
 SETUP /setup  {identity, timingPort, et}  ────►   ◄── {eventPort, keepAlivePort, timingPort}
 GET /info                          ───────────►   ◄── displays, hidDevices, audioFormats, modes…
 TCP connect eventPort              ───────────►   (car now sends POST /command to us there)
 UDP keepalive to keepAlivePort     ───────────►
 RECORD /                           ───────────►
 POST /command modesChanged         ───────────►
 SETUP / {streams:[type 110]}       ───────────►   ◄── {streams:[{type 110, dataPort}]}
 TCP connect dataPort; VideoConfig, IDR, frames ►
 SETUP / {streams:[type 100]}       ───────────►   ◄── {streams:[{type 100, dataPort, controlPort}]}
 RTP audio over UDP                 ───────────►
 POST /feedback every 1 s; screen keepalive every 1 s
                                    ◄───────────   POST /command hidSendReport / changeModes / …
 TEARDOWN / {streams}               ───────────►
```

Directions that are easy to get backwards:

| Thing | Who opens / sends |
|---|---|
| Main RTSP control TCP | phone connects to car |
| Event TCP (`eventPort`) | **phone connects to car**, then the **car sends requests** on it |
| Screen data TCP (`dataPort`) | phone connects to car, phone writes |
| Audio RTP UDP (output) | phone sends to car's `dataPort` |
| Audio RTP UDP (input / microphone) | car sends to the `dataPort` the phone put in its SETUP request |
| Timing UDP | car sends 0xD2 requests to the phone's `timingPort`; phone answers |
| UDP idle keepalive | phone sends to car's `keepAlivePort` |
| `_airplay._tcp` | advertised by the car |
| `_carplay-ctrl._tcp` | advertised by the phone |

(`orangecar/docs/protocol.md` §0, §6.2; `catplay/.../carplay_tx/transmitter.rs` `do_initial_setup`.)

---

## 2. IP setup on the USB network link

### 2.1 Link

After the USB role switch (spec 01) the Pi is USB **host** and the car exposes a CDC-NCM function
(class `02/0D` control + `0A/00/01` data). The Linux `cdc_ncm` host driver creates a netif (`usb0` or
similar). CarPlay runs over this link with **IPv6 link-local addresses only**. The car also runs IPv4
(DHCP server at `.1` on the Jaguar) but its AirPlay port accepted connections only on its IPv6
link-local address (`orangecar/docs/protocol.md` §4.5, §5.1).

### 2.2 Required interface configuration (per NCM netif)

Write these before bringing the link up (`orangecar/docs/protocol.md` §4.5):

| `/proc/sys/net/ipv6/conf/<if>/…` | Value | Reason |
|---|---|---|
| `accept_dad`, `dad_transmits` | 0 | with DAD the fe80 address is *tentative* for ~1 s and `connect()` fails `EADDRNOTAVAIL` |
| `optimistic_dad` | 1 | |
| `accept_ra`, `autoconf`, `router_solicitations` | 0 | no router on this link |
| `addr_gen_mode` | 0 | kernel generates the EUI-64 link-local itself |

| `/proc/sys/net/ipv6/neigh/<if>/…` | Value |
|---|---|
| `delay_first_probe_time` | 0 |
| `retrans_time_ms` | 100 |
| `mcast_solicit` | 100 |

Then: link up; keep every other network manager off the interface (no DHCP client, no privacy addresses,
no LLMNR, no second mDNS identity). On Raspberry Pi OS Trixie that means the netif must be unmanaged by
NetworkManager (a `unmanaged-devices=driver:cdc_ncm` keyfile or udev `NM_UNMANAGED=1`), and the udev
rename must be disabled or finished before use (a rename while the link was UP lost the interface in
`orangecar`). UNCONFIRMED: exact NetworkManager recipe; `orangecar` used systemd-networkd `.link`/`.network`
files matching `Driver=cdc_ncm` with `NamePolicy=kernel`, `MACAddressPolicy=none`, `Unmanaged=yes`.

Wait up to 10 s (poll 100 ms) for a non-tentative `fe80::/10` address on the netif.

Optional: add static IPv4 `<car subnet>.2/24`. Not needed for the session. UNCONFIRMED-FORD.

### 2.3 Finding the car's address and port

Use the first available source, in this order:

1. **iAP2 `CarPlayStartSession` (0x4301)**, if the car sent one: wired attributes group (param 0) holds
   one or more link-local IPv6 address strings without zone index; param 2 is the TCP port (u32);
   param 3 device identifier; param 4 public key (string); param 5 source version
   (`catplay/core/catplay_csm/src/msg/iap2.rs`, struct `CarPlayStartSession`).
2. **mDNS**: browse `_airplay._tcp.local.` on the NCM netif; take SRV port and the AAAA record. If the
   record lists an IPv4 address first, ignore it and use IPv6
   (`catplay/catplay_carplay_tx_gadget/src/client.rs` `connect_bonjour`).
3. **Neighbour discovery**: ping `ff02::1%<if>`, read the neighbour table; the car is the only other
   node. Port **7000** (`orangecar/docs/protocol.md` §4.5 step 6, §5.1).

Every socket address for the car must carry the interface scope id (`fe80::…%<ifindex>`). A link-local
address with scope 0 fails with `EINVAL`/`ENETUNREACH`. Bind all our UDP sockets and listeners to the same
interface (`SO_BINDTODEVICE` or bind to our fe80 with scope).

---

## 3. Service discovery (mDNS / Bonjour)

### 3.1 What the car advertises: `_airplay._tcp`

Instance name `CarPlay` on the Jaguar; SRV port 7000 there (do not hard-code). TXT keys
(`catplay/.../common/bonjour_entry.rs`, `orangecar/docs/protocol.md` §5.1):

| Key | Meaning |
|---|---|
| `srcvers` | receiver SDK version, e.g. `210.81`, `280.33.12.1`, `320.17.3` |
| `features` | 64-bit feature mask as `0x<low32>,0x<high32>` (two hex words, low first) |
| `flags` | status flags hex: bit0 problem, bit1 unconfigured, bit2 audio cable attached |
| `model` | vehicle model string |
| `deviceid` | car MAC `AA:BB:CC:DD:EE:FF` |
| `pi` | HomeKit pairing identifier (UUID). Key for our stored pairing record |
| `pk` | pairing public key, hex (optional) |
| `protovers` | e.g. `1.0` |
| `fv` | firmware version (seen on Jaguar) |

Feature bits that drive our behaviour (`catplay/.../common/features.rs`):

| Bit | Name | Use |
|---|---|---|
| 7 | Screen | |
| 9 | Audio | |
| 18 | AudioPCM | |
| 22 | AudioUnencrypted | |
| 26 | AudioAES128 MFi-SAPv1 | `/auth-setup` supported |
| 30 | UnifiedBonjour | |
| 32 | Car | |
| **37** | **CarPlayControl** | car initiates the session (via `/ctrl-int/1/connect` or `CarPlayStartSession`). If clear, we start by ourselves |
| **38** | **HKPairingAndEncrypt** | HomeKit pairing supported. **Does not mean mandatory**: receivers of the 280 era advertise it and still accept an unpaired `et=1` session |
| 42 | ScreenMultiCodec (HEVC) | |

Parse as `high<<32 | low`. Tolerate a missing or malformed `features`.

UNCONFIRMED-FORD: SYNC 4's `srcvers`, `features` and port. SYNC 4 supports wireless CarPlay, so it is
almost certainly a 3xx-or-later receiver with bits 37 and 38 set; plan for both the invite trigger and
mandatory pairing.

### 3.2 What we advertise: `_carplay-ctrl._tcp`

The car browses `_carplay-ctrl._tcp.local.` as soon as NCM traffic starts (6–7 queries, QU and QM, v4
and v6). Answer as an iPhone would (`orangecar/docs/protocol.md` §5.2,
`catplay/.../ctrl/cp_ctrl_server.rs`, `.../ctrl/cp_ctrl_bonjour_entry.rs`):

Response header: ID 0, flags `0x8400`, no question section. Records, TTL 4500 s, cache-flush bit set on
the unique ones:

1. SRV `iPhone._carplay-ctrl._tcp.local.` priority 0 weight 0 port `<ctrl port>` target `iPhone.local.`
2. AAAA `iPhone.local.` = our NCM link-local
3. A `iPhone.local.` = our IPv4 on the link, only if we have one
4. PTR `<32 nibbles>.ip6.arpa.` → `iPhone.local.`
5. TXT for the instance: `id=<device id>` and `srcvers=566.25.21`
6. PTR `_carplay-ctrl._tcp.local.` → `iPhone._carplay-ctrl._tcp.local.`
7. PTR `_services._dns-sd._udp.local.` → `_carplay-ctrl._tcp.local.`
8. TXT `iPhone._device-info._tcp.local.`: `model=D84AP`

Additional section: NSEC for the instance {TXT, SRV}, host {AAAA} or {A, AAAA}, reverse name {PTR}.

Rules:

- `id` is the same MAC-format string we send as `deviceID` in SETUP (§5.3). `catplay` documents it as the
  phone's Bluetooth MAC. Use a locally generated, persisted MAC. **Do not use the real iPhone's Bluetooth
  MAC** (the car may already know that phone over Bluetooth and could act on it, see `disableBluetooth`
  in §10.4). UNCONFIRMED whether any car cross-checks it.
- `srcvers` must equal the RTSP `sourceVersion` and the `User-Agent` version.
- Ctrl port: any free TCP port (`orangecar` 7100, `catplay` 60000).
- Be authoritative without probing: send the announcement 3 times 250 ms apart, answer every query that
  mentions `_carplay-ctrl` or our host name, and re-announce every 1–2 s until the session is up.
  The car's browse can be one-shot and early (about 3.6 s after role switch on the Jaguar).
- Bind UDP 5353 on `[::]` and `0.0.0.0` with `SO_REUSEADDR`+`SO_REUSEPORT`, `SO_BINDTODEVICE` to the NCM
  netif, join `ff02::fb` and `224.0.0.251`, hop limit / TTL 255. If avahi-daemon runs on the Pi it must
  not answer on this interface (`deny-interfaces=` or disable), otherwise two identities appear.
- A plain avahi announcement lacks NSEC, reverse PTR and uses TTL ~120 s; `orangecar` replaced it with a
  raw responder, but the Jaguar worked with both. A generic mDNS crate is acceptable for v1.

### 3.3 The invite: `GET /ctrl-int/1/connect`

Listen on the ctrl TCP port (dual stack, bound to the NCM netif). The car sends plain HTTP/1.1:

```
GET /ctrl-int/1/connect HTTP/1.1
Host: …
AirPlay-Receiver-Device-ID: 963347909223
```

`AirPlay-Receiver-Device-ID` is the car's 48-bit MAC as an **unsigned decimal integer**
(`963347909223` = `00:E0:4C:02:8A:67`). Reply exactly `HTTP/1.1 200 OK\r\n\r\n` and close. Any other path:
`HTTP/1.1 404 Not Found\r\n\r\n`. `catplay` also answers 404 when the path is right but the
`AirPlay-Receiver-Device-ID` header is missing; an unparsable header value still gets 200 but raises no
invite. (`catplay/.../ctrl/cp_ctrl_session.rs`, `.../ctrl/cp_ctrl_invite.rs`.)

### 3.4 Start-trigger state machine

```
WAIT_LINK ──netif + fe80 ready──► ADVERTISING
ADVERTISING:
   on iAP2 0x4301 CarPlayStartSession (wired group)      → DIAL(addr, port from message)
   on GET /ctrl-int/1/connect                            → DIAL(addr/port from _airplay._tcp cache;
                                                             if cache empty, wait for the record, then dial)
   on _airplay._tcp record seen AND features bit 37 clear → DIAL once (self-invite)
   after 3 s with a known car fe80 and none of the above  → DIAL [fe80]:7000 once (legacy fallback)
DIAL fails → back to ADVERTISING; never run two dials at once; drop extra invites while
             CONNECTING or STREAMING.
```

(`catplay/.../ctrl/cp_ctrl_server.rs` `pop_invite`; `orangecar/docs/protocol.md` §5.3: the Jaguar never
dialled the ctrl port in any run and has bit 37 clear.)

iAP2 interaction (owned by spec 02, stated here because it gates this subsystem): a car that lists
`0x4301` in "messages sent by accessory" expects the phone to send `0x4300 CarPlayAvailability`
(group 0 wired: `available` bool, optional USB transport identifier string) and then sends `0x4301`.
`catplay`'s USB sender does not implement that path and instead answers identification with
`0x1D03 IdentificationRejected` listing `0x4301` (sent) and `0x4300` (received), so the car
re-identifies without them and falls back to the ctrl-int/mDNS path
(`catplay/catplay_carplay_tx_gadget/src/carplay_client_session.rs`, tests
`reject_session_start_then_authenticate_revised_identification`). Recommended for v1: implement the same
rejection, and implement 0x4300/0x4301 as a second strategy. UNCONFIRMED-FORD which one SYNC 4 needs.
`CarPlayStartSession` param 8 `supportsMutualAuthentication` exists; its effect is UNCONFIRMED.

---

## 4. The control channel: RTSP framing

### 4.1 Requests (phone → car)

Text framing, CRLF line ends:

```
<METHOD> <path> RTSP/1.0\r\n
CSeq: <n>\r\n
User-Agent: AirPlay/566.25.21\r\n
[Content-Type: <type>\r\n
 Content-Length: <len>\r\n]
[extra headers]\r\n
\r\n
<body>
```

- Paths are bare (`/setup` or `/` for SETUP, `/info`, `/`, `/command`, `/feedback`, `/pair-setup`,
  `/pair-verify`, `/auth-setup`). Never `rtsp://…`. `orangecar` and `catplay`
  (`catplay/.../carplay_tx/client.rs` `initial_setup`) use `SETUP /setup` for the first SETUP and
  `SETUP /` for stream SETUPs; `carlife-to-carplay` uses `SETUP /` for both. Default: **`/setup` for the
  first SETUP, `/` for stream SETUPs** (the form used by the two references tested on the most cars);
  keep `/` for the first SETUP as a config toggle. A receiver tells the two apart by the presence of a
  `streams` key in the body, not by the path (`playport/.../AirPlaySession.kt` `handleSetup`).
  UNCONFIRMED which a real iPhone sends.
- `CSeq` starts at 1 and increases by 1 per request on that connection.
- `Content-Type` and `Content-Length` appear **only when there is a body**. A bodyless RECORD or
  `/feedback` carries neither (`orangecar`). `carlife-to-carplay` always writes `Content-Length`
  (`0` when there is no body) and its car accepts that too (`.../RtspWire.kt`). Default: omit; config
  toggle to send `Content-Length: 0`.
- Content types: `application/x-apple-binary-plist` (plists), `application/pairing+tlv8` (pairing),
  `application/octet-stream` (`/auth-setup`).
- Extra headers exist only on pairing requests: `X-Apple-HKP: 2` on `/pair-setup` and `/pair-verify`;
  `X-Apple-PD: 1` on `/pair-verify` only (`catplay/.../pairing/pairing_helper_tx.rs`,
  `catplay/.../rtsp_frame/http_header.rs`). `carlife-to-carplay` used HKP `3` against its car; `2` is what
  `orangecar` and `catplay` send. Default 2.

### 4.2 Responses

`RTSP/1.0 <code> <reason>\r\n`, headers (case-insensitive; at least `CSeq`, optionally `Content-Type`,
`Content-Length`, `Server`), blank line, body of `Content-Length` bytes (0 if absent). Limits to
enforce: header block ≤ 16 KiB, body ≤ 1 MiB (`/info` was ~97 KB with icons on the Jaguar).

Status codes seen:

| Code | Meaning for us |
|---|---|
| 200 | ok |
| 4xx on first SETUP | go to the pairing path (§6.3) |
| 403 | pairing required, or `/auth-setup` refused |
| 466 Key Management Error | we sent a bad `et` (0 = Undefined). Not "pairing required" |
| 501 | command not implemented by the car; ignore for optional commands |

### 4.3 Pipelining and reply matching

Requests may overlap (a slow audio SETUP while `/feedback` ticks). **Match replies to requests by
`CSeq`**, never by arrival order. Keep up to 8 unexpected replies for later pickup. The Jaguar once
answered an audio SETUP 3.2 s late; reading it as the reply to `/feedback` shifted every later reply by
one (`orangecar/docs/protocol.md` §6.1, §7.6).

Timeouts: 10 s default; 1.5 s for audio SETUP, `modesChanged`, audio TEARDOWN (then keep waiting up to
10 s in the background for the late reply); 2 s TCP connect; pair-verify 10 s; pair-setup 30 s;
`/auth-setup` 10 s (`catplay/.../carplay_tx/transmitter.rs`, `.../pairing/pairing_helper_tx.rs`).

### 4.4 The event channel (reverse direction)

After SETUP, connect TCP to `car:eventPort` (`TCP_NODELAY`). On this socket the **car is the RTSP
client**:

```
POST /command RTSP/1.0\r\nCSeq: n\r\nContent-Type: application/x-apple-binary-plist\r\n
Content-Length: L\r\n\r\n<bplist>
```

We answer `RTSP/1.0 200 OK\r\nCSeq: n\r\n\r\n`, or with a bplist body plus `Content-Type` and
`Content-Length` when the command has a reply (`changeModes`). Answer in the order the requests arrived.
HID reports arrive in bursts; allow many in flight (`catplay` allows 1024) and never block the reader on
slow work. Messages on this socket that start with `RTSP/` are replies to commands **we** sent on it;
normally we send none (§10.4). The socket is bidirectional in practice: `carlife-to-carplay` sends
`hidSetInputMode` on it, and the car-side implementation in `playport` answers `200` to any request a
real iPhone sends on it (`playport/.../AirPlaySession.kt` `runEventRead`). Use our own CSeq counter for
requests we originate on this socket.

---

## 5. Session bootstrap

### 5.1 Three security profiles

| Profile | When | Control channel | Event channel | Screen | Audio |
|---|---|---|---|---|---|
| **A. None** (`et = 1`) | first attempt on every car | plaintext | plaintext | AES-128-CTR, zero session key (§8.3) | plaintext RTP |
| **B. HomeKit-paired** | first SETUP was refused, or the car is known to enforce pairing | ChaCha20-Poly1305 framed | ChaCha20-Poly1305 framed | ChaCha20-Poly1305 per frame | ChaCha20-Poly1305 per packet |
| C. MFi-SAP (`et = 16`) | never required by any receiver tested; implement last or not at all | plaintext | plaintext | AES-128-CTR, random session key | types 96/102: AES-128-CBC; types 100/101: plaintext |

`catplay`'s classification of receivers (`catplay/.../carplay_tx/transmitter.rs` comment in
`do_initial_setup`): (1) pre-HomeKit, no `/pair-setup` (SDK ~210); (2) supports pairing, advertises bit 38,
allows skipping it (SDK ~280); (3) enforces pairing, unpaired SETUP is refused (403).
UNCONFIRMED-FORD: SYNC 4's class. Assume class 3 is possible.

**No FairPlay (`/fp-setup`) is used in wired CarPlay** by any reference; the phone side needs no Apple
secret and no MFi chip (`orangecar/docs/protocol.md` §6 intro, §3.5 "Why no MFi chip is needed").

### 5.2 Bootstrap algorithm

```
0. bind UDP timing socket on [::]:0 (NCM netif), start the responder (§11.1). Must be running before
   any SETUP: screen SETUP hangs until the car has synced time.
1. TCP connect to the car (2 s timeout), TCP_NODELAY.
2. if a stored pairing exists for this car's `pi`  → go to 5 (pair-verify only) on this connection
3. SETUP (profile A, et = 1)
4. if 2xx → profile A, go to 7
   else   → close this TCP connection, open a NEW one (a receiver that answered 466/403 may stop
            servicing the old socket), continue with 5
5. pair-verify using the stored key; if no stored key, or it fails with a TLV error:
   forget the key, pair-setup (PIN 3939), then pair-verify.
6. switch the connection to encrypted framing; SETUP **without `et`** → must be 2xx, else fail.
7. GET /info
8. TCP connect eventPort (2 s). Encrypted with the Events keys in profile B.
9. start UDP keepalive if `keepAlivePort` was returned.
10. RECORD /   (no body)
11. POST /command modesChanged (§9.2)
12. SETUP screen stream; connect dataPort; send VideoConfig + IDR
13. SETUP audio stream(s), on a separate task so it can never stall video
14. steady state (§11)
```

Order notes:

- Steps 10–12 follow `orangecar` (proven on a legacy receiver). `carlife-to-carplay` (pairing-enforcing
  receiver) does `modesChanged` → screen SETUP → connect dataPort → RECORD → audio SETUP → `modesChanged`
  → RECORD again. Make the RECORD position a config switch (`before_streams` default, `after_screen`).
  UNCONFIRMED which order a real iPhone uses.
- Do not re-run pair-setup on every connection: each run adds a controller to the car's list until it
  refuses new ones (`orangecar/docs/protocol.md` §6.10).
- Some cars keep the pairing identity only in RAM (Mercedes, per `catplay`), so pair-verify with a
  stored key can fail after the car sleeps; the fallback to pair-setup handles it.

### 5.3 First SETUP request body (bplist dict)

Sources: `catplay/.../msg/initial_setup.rs`, `orangecar/docs/protocol.md` §6.2,
`carlife-to-carplay/.../AirPlaySender.kt` `start`.

| Key | Type | Value |
|---|---|---|
| `deviceID` | string | our device id, MAC format `aa:bb:cc:dd:ee:ff` (same as mDNS `id`) |
| `macAddress` | string | MAC format; may equal `deviceID` |
| `name` | string | `iPhone` |
| `model` | string | `iPhone8.1` (sic, used by `orangecar` and `catplay`) or `iPhone14,2` (`carlife-to-carplay`) |
| `osName` | string | `iPhone OS` |
| `osVersion` | string | `15.0.2` |
| `osBuildVersion` | string | `19A404` |
| `sourceVersion` | string | `566.25.21` |
| `sessionUUID` | string | fresh random UUID, uppercase |
| `sessionCorrelationUUID` | string | fresh random UUID, uppercase |
| `timingPort` | int | our UDP timing port |
| `statsCollectionEnabled` | bool | false |
| `updateSessionRequest` | bool | false |
| `keepAliveLowPower` | bool | true. The receiver returns a `keepAlivePort` only when this is true (`playport/.../AirPlaySession.kt` `handleSetup`) |
| `isScreenMirroringSession` | bool | false |
| `features` | array of strings | controller features, §5.5. Empty array is valid |
| `et` | int | profile A: **1**. Profile B: **key omitted**. Profile C: 16 |
| `ekey` | data(16) | profile C only: the session AES key encrypted by the MFi-SAP stream cipher |
| `eiv` | data(16) | profile C only: AES IV, plaintext |

`et` values (`catplay/.../common/features.rs` `AirPlayEncryptionType`): bit 0 (1) = None, bit 4 (16) =
MFi-SAPv1, bit 5 (32) = FairPlay. **0 means Undefined** and makes the receiver demand a key and answer
466 (`orangecar/docs/protocol.md` §7.5).

Optional keys seen in schemas but not sent by working senders: `timingProtocol` (string), `streams`.

### 5.4 First SETUP response

| Key | Type | Use |
|---|---|---|
| `eventPort` | int, required | TCP port for the event channel |
| `timingPort` | int | car's timing port. Ignore: the car pings us. **Do not `connect()` our timing socket to it**; the car re-creates its socket on idle transitions and the port changes (`catplay/.../transmitter.rs`) |
| `keepAlivePort` | int, optional | UDP port for idle keepalives |
| `enabledFeatures` | array of strings, optional | the subset of our `features` the car accepted |

### 5.5 Controller feature strings

Known strings (`catplay/.../msg/enums.rs` `ControllerFeature`, `carlife-to-carplay` `CONTROLLER_FEATURES`):
`uiContext`, `viewAreas`, `cornerMasks`, `focusTransfer`, `h.264Level5.1`, `mainBuffered`, `altScreen`,
`enhancedSiri`, `hevc`, `sessionManagement`, `logTransfer`, `iAPChannel`, `vehicleStateProtocol`,
`videoPlayback`.

Policy: send `[]` in v1 (`orangecar`). Add `viewAreas` only when `/info` shows the main display has
`viewAreas` and we honour them; add `altScreen` only when we drive a second display. Never claim a
feature we do not implement; a car that enables `iAPChannel` will start an iAP2 session inside
`/command iAPSendMessage` (§10.5).

### 5.6 `GET /info`

Request: `GET /info RTSP/1.0`, body = bplist of an empty dict (`orangecar`), or no body
(`carlife-to-carplay`), or `{qualifier: [..], altScreenURLs: [..]}` (`catplay/.../msg/info.rs`
`InfoMessage`). Use the empty dict.

Response bplist (`catplay/.../msg/info.rs` `InfoMessageResponse`; values in brackets are the Jaguar's from
`orangecar/docs/tested-vehicles.md`):

| Key | Type | Notes |
|---|---|---|
| `name` | string | must be `CarPlay` |
| `model`, `manufacturer` | string | |
| `deviceID` | string | car MAC |
| `sourceVersion` | string | receiver SDK version |
| `protocolVersion` | string | `1.0` |
| `features` | int (u64) | same bits as the TXT record |
| `statusFlags` | int | |
| `firmwareRevision`, `hardwareRevision`, `OSInfo` | string | [`Linux 2.2R2 x86`] |
| `bluetoothIDs` | array of strings | car Bluetooth MACs |
| `displays` | array of dict | §5.7 |
| `hidDevices` | array of dict | §10.1 |
| `hidLanguages` | array of strings | |
| `audioFormats` | array of dict | §7.2 |
| `audioLatencies` | array of dict | `type`, `audioType`, `sr`, `ss`, `ch`, `inputLatencyMicros`, `outputLatencyMicros` [65–95 ms] |
| `modes` | dict (same shape as `changeModes` params) | the car's initial resource and app state, §9.3 |
| `keepAliveLowPower` | bool | |
| `keepAliveSendStatsAsBody` | bool | selects screen keepalive opcode 5 instead of 2, §8.2 |
| `extendedFeatures` | array of strings | `enhancedRequestCarUI`, `vocoderInfo`, `ProvidesHighAccuracyTimeStamps` |
| `limitedUI` | bool | driving restrictions active |
| `limitedUIElements` | array of strings | `softKeyboard`, `softPhoneKeypad`, `nonMusicLists`, `musicLists`, `japanMaps` |
| `nightMode` | bool | initial day/night |
| `rightHandDrive` | bool | |
| `oemIcon`, `oemIcons[]`, `oemIconLabel`, `oemIconVisible` | data / array / string / bool | the car's "exit to car UI" icon (`imageData`, `widthPixels`, `heightPixels`, `prerendered`) |
| `hevcInfo` | dict | present when HEVC is supported |
| `buttonInfo` | dict | UNCONFIRMED shape; seen on a Buick |
| `displayPanels` | array | UNCONFIRMED; seen on Audi MIB2 |

**Parsing rule (mandatory):** old receivers send numbers and booleans as strings (`"100"`, `"0x8000"`,
`"8054"`). Every numeric field must accept a plist integer, a decimal string, or a `0x` hex string;
booleans must accept bool, int 0/1 and strings. For `audioInputFormats`/`audioOutputFormats` given as a
bare string without `0x`, the Jaguar meant hex (`"0x54"`), while `catplay`'s Honda test treats `"54"` as
decimal 54 and `carlife-to-carplay` parses strings as hex. Rule: `0x` prefix → hex; otherwise decimal;
log the raw value. UNCONFIRMED for prefix-less strings. Unknown keys must be ignored, missing optional
keys tolerated.

### 5.7 `displays[]` entries

| Key | Type | Notes |
|---|---|---|
| `uuid` | string | goes into the screen SETUP and TEARDOWN. May change per session |
| `widthPixels`, `heightPixels` | int | encode size [1200×512] |
| `widthPhysical`, `heightPhysical` | int, mm | for DPI: `widthPixels / (widthPhysical / 25.4)`, clamp 60–300, default 160 |
| `maxFPS` | int | [30] upper bound for our frame rate |
| `features` | int bits | 1<<1 knobs, 1<<2 low-fidelity touch, 1<<3 high-fidelity touch, 1<<4 touchpad |
| `primaryInputDevice` | int | 0 unknown (old units), 1 touchscreen, 2 touchpad, 3 knob |
| `edid` | data | optional |
| `type` | int | 111 on secondary (instrument cluster) displays |
| `uid`, `properties`, `initialURL`, `zoomFactor` | | secondary-display keys |
| `viewAreas` | array of dict | `originXPixels`, `originYPixels`, `widthPixels`, `heightPixels` (signed), optional `safeArea` (same four keys), optional `viewAreaStatusBarEdge` (1 bottom, 2 driver side) |
| `initialViewArea` | int | index into `viewAreas` |
| `viewAreaTransitionControl`, `cornerMasks` | bool | |

Display choice: the first display without `type == 111`; if several, the one with `viewAreas`, else the
largest. Require even width and height. Our UI must be rendered at exactly `widthPixels × heightPixels`;
when `viewAreas` exists, draw the UI inside `viewAreas[initialViewArea]` and keep important controls
inside its `safeArea`. UNCONFIRMED-FORD: resolution and whether the 8"/12" SYNC 4 screens use view areas.

---

## 6. Pairing and channel encryption (profile B)

Standard HomeKit Accessory Protocol pairing, phone = HAP controller, car = HAP accessory. Sources:
`catplay/core/catplay_hap/src/backend/pair_setup.rs`, `pair_verify.rs`, `tlv.rs`, `hkdf.rs`;
`catplay/.../cipher/chacha.rs`; `catplay/.../rtsp_transport/airplay_cipher_codec.rs`;
`orangecar/docs/protocol.md` §6.10; `carlife-to-carplay/.../AirPlaySender.kt`.

### 6.1 Primitives

- **TLV8**: items `type(1) len(1) value(len)`; a value longer than 255 bytes is split into consecutive
  items of the same type. Types: `0x00` Method, `0x01` Identifier, `0x02` Salt, `0x03` PublicKey,
  `0x04` Proof, `0x05` EncryptedData, `0x06` State, `0x07` Error, `0x08` RetryDelay, `0x09` Certificate,
  `0x0A` Signature, `0x0C` FragmentData, `0x0D` FragmentLast, `0x13` Flags, `0xFF` Separator.
  Error values: 1 unknown, 2 authentication, 3 backoff, 4 max peers, 5 max tries, 6 unavailable, 7 busy.
  A response containing an Error item fails the exchange.
- **HKDF**: HKDF-SHA-512 (extract with salt, expand with info, counter byte 1), output 32 bytes.
- **AEAD**: ChaCha20-Poly1305 (IETF, 96-bit nonce), 16-byte tag appended to the ciphertext.
  "Nonce from label" = 4 zero bytes followed by the 8 ASCII label bytes. "Nonce from counter" = 4 zero
  bytes followed by a 64-bit little-endian counter.
- **Identity** (persist on disk, mode 0600, write atomically): our pairing identifier (a UUID string),
  our Ed25519 long-term key pair, and a table `accessory pairing id (UUID) → accessory Ed25519 public key`.

### 6.2 pair-setup (only when no key is stored for this car)

`POST /pair-setup`, `Content-Type: application/pairing+tlv8`, `X-Apple-HKP: 2`. SRP-6a with the RFC 5054
3072-bit group, g = 5, SHA-512, user name `Pair-Setup`, **password `3939`** (fixed CarPlay PIN; no PIN is
shown to the user).

| Msg | Direction | TLV items |
|---|---|---|
| M1 | → | Method = 0, State = 1 |
| M2 | ← | State = 2, Salt (16), PublicKey B (384) |
| M3 | → | State = 3, PublicKey A (384), Proof M1 (64) |
| M4 | ← | State = 4, Proof M2 (64) |
| M5 | → | State = 5, EncryptedData |
| M6 | ← | State = 6, EncryptedData |

- Notation: `H` = SHA-512; `PAD(v)` = v as big-endian, left-padded with zeros to 384 bytes; `MIN(v)` =
  v as big-endian with no leading zero bytes. Byte forms, as implemented identically by the sender in
  `carlife-to-carplay/.../PhonePairing.kt` (`SrpController`) and the receiver in
  `playport/.../Srp6a.kt`, and consistent with `catplay/core/catplay_hap/src/srp/mod.rs`:
  - `x = H(salt | H("Pair-Setup:3939"))` (user name, a colon, the PIN)
  - `k = H(MIN(N) | PAD(g))` (N is already 384 bytes)
  - `A = g^a mod N`, sent as `PAD(A)`; `B` is used in hashes exactly as received (384 bytes)
  - `u = H(PAD(A) | PAD(B))`; reject `B mod N == 0` and `u == 0`
  - `S = (B − k·g^x)^(a + u·x) mod N`
  - `K = H(MIN(S))` (64 bytes; the premaster is **not** padded)
  - `M1 = H( (H(MIN(N)) xor H(MIN(g))) | H("Pair-Setup") | salt | PAD(A) | PAD(B) | K )`
    (`MIN(g)` is the single byte `05`)
  - `M2 = H( PAD(A) | M1 | K )`; verify it in constant time
  - `a`: 32 random bytes in `carlife-to-carplay`, 64 in `catplay`; use 64.
  Still required: a known-answer test against a second implementation before going to the car.
- M5 plaintext is a TLV: Identifier = our pairing id (ASCII), PublicKey = our Ed25519 public key (32),
  Signature = Ed25519 over `X | pairing id | public key`, with
  `X = HKDF(salt "Pair-Setup-Controller-Sign-Salt", ikm K, info "Pair-Setup-Controller-Sign-Info")`.
  Encrypt with key `HKDF("Pair-Setup-Encrypt-Salt", K, "Pair-Setup-Encrypt-Info")`, nonce label
  `PS-Msg05`, no AAD.
- M6: decrypt with the same key, nonce label `PS-Msg06`. Inner TLV: Identifier (accessory pairing id,
  a UUID string), PublicKey (32), Signature over
  `HKDF("Pair-Setup-Accessory-Sign-Salt", K, "Pair-Setup-Accessory-Sign-Info") | id | public key`.
  Verify, then store `id → public key`.
- SRP math takes hundreds of milliseconds on small CPUs; run it off the async reactor.

### 6.3 pair-verify (every paired connection)

`POST /pair-verify`, `Content-Type: application/pairing+tlv8`, `X-Apple-HKP: 2`, `X-Apple-PD: 1`.

| Msg | Direction | TLV items |
|---|---|---|
| M1 | → | State = 1, PublicKey = our fresh X25519 public key (32) |
| M2 | ← | State = 2, PublicKey = car's X25519 public key (32), EncryptedData |
| M3 | → | State = 3, EncryptedData |
| M4 | ← | State = 4 |

- `shared = X25519(our secret, car public)` (32 bytes). This is the **session shared secret** for all
  later key derivation.
- Verify key: `HKDF("Pair-Verify-Encrypt-Salt", shared, "Pair-Verify-Encrypt-Info")`.
- M2 EncryptedData: nonce label `PV-Msg02`; inner TLV Identifier (accessory id) + Signature over
  `car X25519 public | accessory id | our X25519 public`, verified with the stored accessory key.
  Unknown id or bad signature → authentication error → forget the key and run pair-setup.
- M3 EncryptedData: nonce label `PV-Msg03`; inner TLV Identifier (our id) + Signature (our Ed25519) over
  `our X25519 public | our id | car X25519 public`.
- The M4 response is still plaintext. **Everything after it on this TCP connection is encrypted.**

### 6.4 Derived keys

All `HKDF-SHA512(ikm = shared, salt, info)`, 32 bytes:

| Channel | Salt | We encrypt with (info) | We decrypt with (info) |
|---|---|---|---|
| Main RTSP control | `Control-Salt` | `Control-Write-Encryption-Key` | `Control-Read-Encryption-Key` |
| Event channel | `Events-Salt` | `Events-Read-Encryption-Key` | `Events-Write-Encryption-Key` |
| Stream, phone → car (screen, audio out) | `DataStream-Salt<id>` | `DataStream-Output-Encryption-Key` | — |
| Stream, car → phone (microphone) | `DataStream-Salt<id>` | — | `DataStream-Input-Encryption-Key` |

`<id>` is the stream's `streamConnectionID` printed as an **unsigned decimal** string with no separator
(`DataStream-Salt13164771601038066357`). The event-channel keys look swapped because the car is the
writer there. (`catplay/.../cipher/chacha.rs` `compute_keys`; `carlife-to-carplay/.../AirPlaySender.kt`
lines building `ControlCipher` for control and events.)

The Input key for microphone packets is confirmed from the car side: `playport` (a receiver that is
used against real iPhones) seals microphone RTP with `DataStream-Input-Encryption-Key` for the stream's
`streamConnectionID` (`playport/.../CarPlayMediaEngine.kt`, `.../MicrophonePacketizer.kt`), and `catplay`
derives the same pair. UNCONFIRMED only in the sense that no sender reference has decrypted paired
microphone audio from a production head unit.

### 6.5 Encrypted RTSP framing (control and event channels)

The plaintext byte stream (ordinary RTSP text + bodies) is cut into blocks. **When sending, use at most
1024 plaintext bytes per block** (`orangecar`; accepted by every decoder read). **When receiving, accept
any block length up to 16384** (the references disagree on the maximum: `orangecar` 1024, `catplay`
sends up to 1422 and rejects longer blocks, `carlife-to-carplay` and `playport` use 16384 =
`0x4000`). Each block on the wire:

```
[u16 LE plaintext length N] [N bytes ciphertext] [16 bytes tag]
```

AAD = the two length bytes. Nonce from counter; one counter per direction per connection, starting at 0,
+1 per block. A decrypt failure is fatal for the connection.

### 6.6 MFi-SAP `/auth-setup` (profile C, optional)

This is how the **car proves it holds an MFi chip to the phone** on the AirPlay layer (the iAP2 layer has
its own certificate + challenge exchange, spec 02). The phone is the verifier. A fake phone can skip it
or accept the result without checking the certificate chain; nothing in it authenticates the phone.

`POST /auth-setup`, `Content-Type: application/octet-stream`:

- Request body (33 bytes): `0x01 | our X25519 public key (32)`.
- Response body: `car X25519 public (32) | u32 BE certLen | MFi certificate | u32 BE sigLen | signature`.
- `shared = X25519(ours, car's)`; `aesKey = SHA-1("AES-KEY" | shared)[0..16]`,
  `aesIV = SHA-1("AES-IV" | shared)[0..16]`; AES-128-CTR keystream decrypts the signature. The signature
  is the MFi chip's signature over `SHA-1(carPub | ourPub)` (MFi 2.0C chips) or `SHA-256(...)` (3.0).
- To use profile C: generate random 16-byte `key` and `iv`; `ekey` = `key` XOR the **continuing**
  keystream of that same AES-CTR instance (after the signature bytes); send `et = 16`, `ekey`, `eiv = iv`
  in SETUP.

(`catplay/core/catplay_hap/src/backend/auth_setup.rs`.) The Jaguar answers `/auth-setup` with 403 and
does not need it. Default: never call it.

---

## 7. Streams

### 7.1 Stream types

| `type` | Name | Transport | Direction | Notes |
|---|---|---|---|---|
| 96 | GeneralAudio | UDP RTP | → | legacy AirPlay audio; not used in CarPlay sessions |
| **100** | **MainAudio** | UDP RTP | → and ← (when `input: true`) | media, telephony, speech recognition, alerts. Requires MainAudio resource ownership |
| **101** | **AltAudio** | UDP RTP | → | UI sounds, navigation prompts mixed by the car over whatever plays |
| 102 | MainHighAudio | UDP RTP | → | high-quality media (AAC-LC / ALAC) on newer receivers |
| 103 | BufferedAudio | TCP (UNCONFIRMED) | → | feature `mainBuffered`; not implemented by any sender reference |
| 104–109 | redundancy / aux in / aux out variants | | | names only (`catplay/.../msg/streams.rs` comment); unused |
| **110** | **Screen** (main) | TCP | → | H.264 (or HEVC) |
| 111 | AltScreen | TCP | → | instrument cluster; needs feature `altScreen` |
| 130 | iAP2 data stream | TCP | ↔ | wireless-only iAP2 tunnel, `clientTypeUUID E9459FD0-BCAD-4C45-820F-1E72447EF2F2`; not used on wired |

RTP payload type = the stream `type` (100, 101, 102).

### 7.2 `audioFormats[]` in `/info`

Each entry: `type` (100/101/102), `audioType` (string; absent on SDK 210.81), `audioInputFormats` and
`audioOutputFormats` (bit masks). "Output" = car plays it (phone → car); "input" = car microphone
(car → phone).

`audioType` strings: `default`, `media`, `telephony`, `speechRecognition`, `alert`, `compatibility`.

Audio format bits (`catplay/.../msg/streams.rs` `AudioFormat`):

| Bit | Format | Bit | Format |
|---|---|---|---|
| 2 | PCM 8000/16/mono | 3 | PCM 8000/16/stereo |
| 4 | PCM 16000/16/mono | 5 | PCM 16000/16/stereo |
| 6 | PCM 24000/16/mono | 7 | PCM 24000/16/stereo |
| 8 | PCM 32000/16/mono | 9 | PCM 32000/16/stereo |
| 10 | PCM 44100/16/mono | 11 | PCM 44100/16/stereo |
| 12 | PCM 44100/24/mono | 13 | PCM 44100/24/stereo |
| 14 | PCM 48000/16/mono | 15 | PCM 48000/16/stereo |
| 16 | PCM 48000/24/mono | 17 | PCM 48000/24/stereo |
| 18–21 | ALAC 44100/16, 44100/24, 48000/16, 48000/24 stereo | 22, 23 | AAC-LC 44100, 48000 stereo |
| 24, 25 | AAC-ELD 44100, 48000 stereo | 26, 27 | AAC-ELD 16000, 24000 mono |
| 28, 29, 30 | OPUS 16000, 24000, 48000 mono | 31, 32 | AAC-ELD 44100, 48000 mono |
| 43 | AAC-ELD 32000 mono | 33+ | surround / newer codecs, ignore |

Jaguar example: media out `0x8000` (bit 15 only); telephony in/out `0x54` (bits 2, 4, 6);
speechRecognition `0x40`; alert `0x800`; compatibility `0x54` / `0x854`.

### 7.3 Format selection (v1: PCM only)

| Purpose | `type` | `audioType` | `input` | Preference order (first bit the car lists) |
|---|---|---|---|---|
| Music, video sound, navigation voice (v1) | 100 | `media` | false | bit 15 (48k stereo), bit 11 (44.1k stereo) |
| Phone call (HFP bridge) | 100 | `telephony` | true | bit 6 (24k mono), bit 4 (16k mono), bit 8, bit 14; use the same rate both ways, chosen from the intersection of input and output masks |
| Voice assistant / dictation | 100 | `speechRecognition` | true | bit 6, bit 4 |
| Ringtone / alert | 100 | `alert` | false | bit 11, bit 15, bit 10, bit 14 |
| UI sounds, prompts over car radio (optional) | 101 | `default` | false | PCM bits from the type-101 entries, else OPUS bit 30 |

If the car lists no entry with a matching `audioType` (SDK 210.81), use the type-100 entry without
`audioType`, or `compatibility`. Compressed codecs are optional later work: AAC-LC 1024 frames/packet,
AAC-ELD 480, ALAC 352, OPUS 20 ms (rate/50; 960 at 48 kHz) (`catplay/carplay/catplay_audio/src/asbd.rs`,
`.../codec/native/**`). UNCONFIRMED: exact RTP payload encapsulation for AAC/OPUS (raw codec frame as the
whole payload is what the references do).

**Only one type-100 stream exists at a time.** To change `audioType`: TEARDOWN type 100 → `modesChanged`
→ SETUP type 100 with the new `audioType`.

### 7.4 Stream SETUP

`SETUP / RTSP/1.0`, body `{ streams: [ <one descriptor> ] }`. Send one stream per request.

Screen descriptor (`catplay/.../msg/stream_desc.rs` `StreamDescriptionScreen`):

| Key | Type | Value |
|---|---|---|
| `type` | int | 110 |
| `streamConnectionID` | int | random 64-bit, non-zero. Written as a **signed 64-bit** plist integer holding the bit pattern (values ≥ 2^63 appear negative). `orangecar` and `carlife-to-carplay` restrict it to `1 … 2^63−1`; do that |
| `latencyMs` | int | 25 |
| `uuid` | string | `displays[n].uuid` |

Audio descriptor (`StreamDescriptionAudio`, `orangecar/docs/protocol.md` §6.5):

| Key | Type | Value |
|---|---|---|
| `type` | int | 100 / 101 / 102 |
| `streamConnectionID` | int | profile A/C: **0**. Profile B: random `1 … 2^63−1` (it keys the cipher) |
| `audioFormat` | int | exactly one bit from §7.2 |
| `audioType` | string | §7.3 |
| `audioLatencyMs` | int | 100 (`orangecar`); `carlife-to-carplay` used 250 for PCM, 1000 for AAC; clamp to 32–2000 |
| `input` | bool | true when we want the car microphone |
| `controlPort` | int | our UDP RTCP port (bind one per stream; nothing useful arrives, but it must exist) |
| `dataPort` | int | **only when `input` is true**: our UDP port where the car sends microphone RTP |
| `supportsRTPPacketRedundancy` | bool | false |
| `supportsHighAccuracyTimestamps` | bool | true |
| `spf` | int | optional; frames per packet (352 for PCM). `carlife-to-carplay` sends it, `orangecar` does not |

No `uuid`, no per-stream key material in the audio descriptor.

Response: `{ streams: [ { type, dataPort, controlPort?, streamConnectionID?,
supportsRTPPacketRedundancy?, supportsHighAccuracyTimestamps? } ] }`. Find the entry whose `type` matches;
`dataPort` is required (TCP port for screens, UDP port for audio). `streamConnectionID` may be absent in
replies (default 0). A reply without the entry, or a non-2xx, means the stream was refused.

The Jaguar answered audio SETUP in 340–410 ms (once 3.2 s) and screen SETUP only after its time sync
succeeded.

### 7.5 Stream TEARDOWN

`TEARDOWN / RTSP/1.0`, body `{ streams: [ { type: <t>, uuid?: <display uuid for screens> } ] }`.
Stop writing and close the data socket **before** sending the TEARDOWN for a screen. Wait for the reply
before issuing a new SETUP for the same type (`catplay/.../carplay_tx/transmitter_impl.rs`
`drain_teardown_queue`, `.../msg/teardown.rs`).

Whole-session end: TEARDOWN each open stream, then a `TEARDOWN /` with **no body**, then close event,
control and UDP sockets. `carlife-to-carplay` sends exactly that after a final `modesChanged` that
releases both resources (`.../AirPlaySender.kt` `retireGracefully`), and the receiver in `playport`
treats a TEARDOWN without `streams` as "tear down every active stream" (`handleTeardown`). `orangecar`
sends only the screen TEARDOWN. Not car-tested on a legacy receiver. In practice the session ends when the
ignition cuts power; the car handles abrupt loss.

---

## 8. Screen stream wire format

Sources: `catplay/.../screen/screen_frame.rs`, `screen_frame_ext.rs`, `screen_frame_codec.rs`,
`screen/tx/screen_tx_session.rs`; `orangecar/docs/protocol.md` §6.4;
`carlife-to-carplay/.../VideoPackets.kt`.

### 8.1 Frame header (128 bytes, little-endian)

```
offset size field
0      4    body_size   u32 LE: number of bytes following the header
4      1    opcode
5      1    small_param[0]
6      1    small_param[1] = flags
7      1    small_param[2]
8      120  params[0..15], 8 bytes each (params[i] at offset 8 + 8*i); unused bytes zero
```

Opcodes: 0 VideoFrame, 1 VideoConfig, 2 KeepAlive, 3 ForceKeyFrame (not sent by us), 4 Ignore,
5 KeepAliveWithBody.

Flags (byte 6): 0x01 ShowHUD, 0x02 RespectTimestamps, **0x04 Encrypted**, 0x08 UseFormatDescription
(HEVC `stsd` config body), 0x20 Suspended, 0x40 ClearScreen, 0x80 InterestingFrame.

| Opcode | Header fields | Body |
|---|---|---|
| 1 VideoConfig | byte 6 = `0x04`; params[1] (bytes 16..24) = width as f32 LE at 16, height as f32 LE at 20 (the encoded picture size). Optional: params[3], params[4] (bytes 32..48) = view area, all zero when unused | `avcC` record, **always plaintext** |
| 0 VideoFrame | params[0] (bytes 8..16) = presentation timestamp, u64 LE NTP 32.32 | one access unit in AVCC form, **encrypted** |
| 2 KeepAlive | all zero except opcode; `body_size` 0 | none |
| 5 KeepAliveWithBody | params[14] = f32 0.0 at 120, f32 `body_size` at 124 | bplist stats dict, plaintext |

Variant observed from the paired sender in `carlife-to-carplay` (works on its car): VideoConfig has
byte 6 = `0x16`, byte 7 = `0x01`, NTP at bytes 8..16, width/height f32 at 16/20, repeated at 40/44, and
display width/height at 56/60; VideoFrame sets byte 5 = `0x10` on keyframes. Start with the minimal form
in the table; keep the variant as a fallback switch for paired sessions. UNCONFIRMED which fields
receivers actually read beyond width/height and the Encrypted flag.

`avcC` body: `01 | sps[1] | sps[2] | sps[3] | FF | E1 | u16 BE spsLen | SPS | 01 | u16 BE ppsLen | PPS`
(NAL length size 4; SPS/PPS without start codes).

VideoFrame body: every NAL of the access unit as `u32 BE length | NAL bytes`. Drop AUD NALs (type 9).
SPS/PPS may stay in-band in the IDR access unit as well. One access unit = one frame; limit 4 MiB.

Timestamp: `orangecar` writes NTP 32.32 time since stream start; `catplay` writes the local media clock;
`carlife-to-carplay` writes its timing-synced NTP clock. With the RespectTimestamps flag clear the car
displays frames on arrival, so the absolute value is not critical. Use the same clock as the timing
responder (§11.1): monotonic time + 2 208 988 800 s, as 32.32 fixed point.

### 8.2 Ordering rules

1. First message on a new data connection: VideoConfig.
2. Then an IDR access unit. Discard encoder output until the first IDR.
3. Then frames in decode order. No B-frames.
4. Re-send VideoConfig whenever SPS/PPS change, and immediately before the IDR that answers a
   `forceKeyFrame`.
5. Keepalive every 1 s on the data connection: opcode 5 when `/info.keepAliveSendStatsAsBody` is true,
   else opcode 2. Stats body keys: `txUsageAvg` (real, bytes/s), `encoderCurrentFPS` (int),
   `sentFramesAvg` (int), `queuedFramesAvg` (int), `lossAvg` (real). `orangecar` sends a 42-byte bplist of
   an empty dict instead, which the Jaguar accepts. Keepalives are never encrypted and do not advance any
   cipher state.
6. If a write blocks for more than 2 s, treat the car as gone and end the session.
7. Bound the send queue (8 frames in `catplay`); when full, drop non-key frames up to the next IDR and
   request an IDR from the encoder rather than building latency.

Nothing useful is read from the data socket; drain and ignore.

### 8.3 Screen encryption

**Profiles A and C — AES-128-CTR:**

```
sid = decimal string of streamConnectionID (unsigned)
key = SHA-512( "AirPlayStreamKey" | sid | sessionKey16 )[0..16]
iv  = SHA-512( "AirPlayStreamIV"  | sid | sessionKey16 )[0..16]
```

`sessionKey16` = 16 zero bytes in profile A; the random AES key from §6.6 in profile C. CTR with a
128-bit big-endian counter starting at `iv`. Only VideoFrame bodies are encrypted. The keystream is
**continuous across frames**: leftover bytes of a partial block are consumed by the next frame, never
skipped. `body_size` = plaintext length. There is no unencrypted screen mode: `et = 1` still means this
cipher with a zero session key (`catplay/.../screen/screen_frame_codec.rs` `new_with_flags`,
`.../cipher/aes.rs`).

Test vector: `sid = "0"`, zero session key → key `51376cf5cf85231963cec9ba9f4806b6`,
iv `025641101bed4a53c861a33a234074e2` (`orangecar/docs/protocol.md` §6.4). The classic bug is keying with
id 0 while advertising a random id.

**Profile B — ChaCha20-Poly1305:** key = DataStream Output key for this stream's id (§6.4). Per
VideoFrame: nonce from a counter starting at 0 that advances **only for VideoFrame messages**; the header
is written with `body_size = plaintext length + 16`; AAD = the complete 128-byte header; wire =
header | ciphertext | tag(16).

### 8.4 H.264 parameters

Negotiation is one-sided: the car states the display in `/info`; the sender picks the stream.

| Parameter | Rule |
|---|---|
| Resolution | exactly `displays[n].widthPixels × heightPixels` (even numbers) |
| Frame rate | `min(30, maxFPS)` default; 20–25 is acceptable and saves CPU |
| Profile | Constrained Baseline or Baseline in v1 (what `orangecar` runs on a legacy receiver). Main/High are what real iPhones send to newer units; keep as an option. UNCONFIRMED-FORD |
| Level | lowest level that fits resolution × fps (3.1 up to 1280×720@30, 4.0 up to 1920×1080@30). Do not exceed 4.2 unless the car enabled `h.264Level5.1` |
| B-frames | none |
| GOP | IDR every 0.5–2 s (`orangecar`: 15 frames at 30 fps). Every frame IDR is unnecessary |
| Rate control | ~3 Mbit/s default with VBV buffer ≈ 1 s; USB link is not the constraint |
| Headers | SPS/PPS repeated with every IDR |
| Slices | one slice per picture recommended. UNCONFIRMED whether multi-slice is accepted everywhere |
| Colour | 4:2:0 8-bit, limited range, BT.709 for HD sizes (UNCONFIRMED; `catplay` test fixtures use BT.601) |
| HEVC | only if `hevcInfo` is present and feature `hevc` was enabled; config body becomes an `stsd`-style `hvc1`/`hvcC` box with flag 0x08. Not for v1 |

The Raspberry Pi 5 has **no hardware H.264 encoder**; use a software encoder (x264 `superfast` +
`zerolatency`, or OpenH264 constrained baseline). x264 `ultrafast` disables deblocking and looks blocky.
`orangecar` measured ~0.66 of one RK3588 core at 1200×512@30.

### 8.5 Keyframe requests and screen hand-back

- `forceKeyFrame` command from the car (`params.uuid` optional = display): produce an IDR at once, send
  VideoConfig then the IDR.
- After regaining the screen resource (§9.4), force a keyframe.
- Giving the screen to the car permanently: stop the encoder, close the data socket,
  `TEARDOWN {type 110, uuid}`, `modesChanged` screen 2/2. Taking it back: `modesChanged` 1/1, new SETUP
  110 with a **new** `streamConnectionID` (new keys, counters reset), VideoConfig, IDR. UNCONFIRMED whether
  cars keep a session with no screen stream alive indefinitely.

---

## 9. Modes, resources and app states

Sources: `catplay/.../modes/change_modes.rs`, `modes_changed.rs`, `state.rs`;
`orangecar/docs/protocol.md` §6.3, §7.6; `carlife-to-carplay/.../SessionModes.kt`.

### 9.1 Vocabulary

| Enum | Values |
|---|---|
| `resourceID` | 1 MainScreen, 2 MainAudio |
| entity | 0 none, **1 controller (phone)**, 2 accessory (car) |
| `transferType` | 1 Take, 2 Untake, 3 Borrow, 4 Unborrow |
| `transferPriority` | 100 nice-to-have, 500 user-initiated |
| constraint (`takeConstraint`, `borrowConstraint`, `unborrowConstraint`) | 100 anytime, 500 user-initiated, 1000 never |
| `appStateID` | 1 speech, 2 phoneCall, 3 turnByTurn |
| `speechMode` | −1 none, 1 speaking, 2 recognizingSpeech |

The **phone is the arbiter**: the car asks with `changeModes`, the phone decides and announces the
authoritative state with `modesChanged`.

### 9.2 `modesChanged` (phone → car, `POST /command` on the main control channel)

```
{ type: "modesChanged",
  params: {
    resources: [ { resourceID: 1, entity: E, permanentEntity: P },
                 { resourceID: 2, entity: E, permanentEntity: P } ],
    appStates: [ { appStateID: 2, entity: 0|1 },
                 { appStateID: 3, entity: 0|1 },
                 { appStateID: 1, entity: 0|1, speechMode: -1|1|2 } ] } }
```

Optional `reasonStr` (string) in `params`; omit when empty. All numbers are plist integers.
Default state: both resources `entity 1, permanentEntity 1`; all app states entity 0; `speechMode −1`.
A non-2xx reply to the first `modesChanged` is fatal. The Jaguar answers `200` with an empty dict in ~4 ms.

Resource state encoding:

| Meaning | `entity` | `permanentEntity` |
|---|---|---|
| phone owns | 1 | 1 |
| car borrowed from phone | 2 | 1 |
| car owns | 2 | 2 |
| phone borrowed from car | 1 | 2 |

### 9.3 `/info.modes` and `changeModes` (car → phone, event channel)

```
{ type: "changeModes",
  params: { reasonStr: "…",
            resources: [ { resourceID, transferType, transferPriority?,
                           takeConstraint?, borrowConstraint?, unborrowConstraint? } ],
            appStates: [ { appStateID, state?: bool, speechMode?: int } ],
            initialPermanentEntity?: [ { resourceID, permanentEntity, takeConstraint?, borrowConstraint? } ] } }
```

`/info.modes` has the same `params` shape and is the car's initial request (the Jaguar's: MainScreen
Take, `takeConstraint 100`).

Handling per resource request:

| `transferType` | New state | Reply |
|---|---|---|
| 3 Borrow | entity 2, permanent unchanged | accept |
| 4 Unborrow | entity = permanent | accept |
| 2 Untake | entity 1, permanent 1 (we claim what the car gave up). `catplay`'s resource model instead marks the resource unclaimed until someone takes it; since our UI always wants both resources, claim them | accept |
| 1 Take | entity 2, permanent 2 | accept when `transferPriority` is 500 (user pressed something); otherwise policy. `orangecar` refuses with `{status: 1}`; `carlife-to-carplay` and `catplay` accept. Default: accept |

App-state entries from the car (`state: true` on phoneCall or turnByTurn, or a `speechMode`) mean the
**car** is doing that activity (native call, native navigation prompt): record entity 2 for it.

Reply body (bplist, HTTP 200): `{ status: 0, params: { resources: […], appStates: […] } }` with the
resulting state in `modesChanged` form. Refusal: `{ status: <non-zero> }`.

**Then, after the reply, send a fresh `modesChanged` on the control channel** with the resulting state.
Without it the Jaguar stayed silent for the rest of a 70-minute drive after its first MainAudio borrow.

Examples from the Jaguar: `"Request Main Audio"` = `{resourceID 2, transferType 3, transferPriority 500,
unborrowConstraint 500}`, later `"Release Main Audio Request"` (type 4); `"Request Screen"` /
`"Release screen"` around the reverse camera; a borrow at every switch-off.

### 9.4 Effects on streams

| Event | Action |
|---|---|
| Car borrows or takes MainScreen | keep the screen stream open; stop sending frames or keep sending (the car hides them). Ignore touch reports. Recommended: pause the encoder, keep keepalives |
| Screen returns to phone (Unborrow/Untake, or we take it) | force keyframe, resend VideoConfig + IDR, re-announce modes |
| Car borrows or takes MainAudio | stop sending type-100 RTP (or send silence); do not SETUP a new type-100 stream while borrowed (wait up to 60 s) |
| MainAudio returns | resume RTP; if silent afterwards, TEARDOWN + SETUP type 100 again |

**Never announce that the car owns MainAudio and then SETUP a type-100 stream.** The Jaguar never
answered that SETUP, stopped reading video 1.1 s later and dropped USB 2.3 s after that. One piece of
state must drive both the `modesChanged` content and the decision to open audio.

Initial screen sync (UNCONFIRMED, bench-tested only): when `/info.modes` shows MainScreen Take with
`takeConstraint 100`, first send `modesChanged` with MainScreen 2/2, then the normal 1/1, so the car sees
a transfer to the phone and switches its display to CarPlay without the user pressing the CarPlay icon.
Provide an off switch.

### 9.5 `requestUI`

`{ type: "requestUI", params: { url?: string } }` = the user pressed the CarPlay button or a shortcut.
It is **not** a session start signal. Action: if the car owns or borrowed the screen, take it back
(state 1/1, `modesChanged`), force a keyframe; pass `url` (for example `maps:` or `nowplaying:` style
strings, values UNCONFIRMED) to the UI layer to pick the app to show. Reply 200.

### 9.6 App-state use for this project

| Local activity | `modesChanged` change | Audio |
|---|---|---|
| HFP call ringing | none | optional `alert` stream |
| HFP call active | phoneCall entity 1 **before** the stream | TEARDOWN media; SETUP type 100 `telephony`, `input: true` |
| Call ended | phoneCall entity 0 | TEARDOWN telephony; SETUP `media` again |
| Voice assistant listening | speech entity 1, `speechMode 2` | SETUP type 100 `speechRecognition`, `input: true` |
| Assistant talking | `speechMode 1` | same stream |
| Assistant done | speech entity 0, `speechMode −1` | back to `media` |
| Turn-by-turn guidance running | turnByTurn entity 1 | prompts via media stream (v1) or AltAudio |

Telephony and alert streams were only bench-tested by `orangecar` (not confirmed on its car).
UNCONFIRMED-FORD.

---

## 10. Input and commands

### 10.1 HID devices declared by the car

`/info.hidDevices[]` entries (`catplay/.../msg/info.rs` `HidDevice`): `uuid` (string), `name`,
`hidDescriptor` (data: a USB HID report descriptor), `displayUUID`, optional `hidVendorID`,
`hidProductID`, `hidCountryCode`. **The phone registers no HID devices of its own.**

### 10.2 `hidSendReport` (car → phone, event channel)

Flat dictionary, no `params` wrapper:

```
{ type: "hidSendReport", uuid: <device uuid string>, hidReport: <data>, timestamp?: <u64 NTP> }
```

Reply 200 with no body, immediately. Expect bursts of 60–120 reports per second during a drag.

### 10.3 Decoding reports

**Parse each device's descriptor with a generic HID report-descriptor parser; never hard-code byte
layouts.** Requirements for the parser:

- Global items: Usage Page, Logical Min/Max, Report Size, Report Count, Report ID. Local: Usage, Usage
  Min/Max. Main: Input, Collection, End Collection. 1-, 2- and 4-byte item data.
- Bit-exact field extraction, little-endian, with or without report IDs (if any report ID is declared,
  the first report byte is the ID).
- Array fields (`Input(Data, Array)`): the field value is an index into the usage list
  (Logical Min = first usage). Some cars declare key arrays as `Input(Constant, Array)`; ignore the
  Constant bit when usages are present (`orangecar/docs/protocol.md` §6.6).
- Classify the device by top-level collection usage: Digitizer page 0x0D usage 0x04 (touch screen) or
  0x05 (touch pad); Consumer 0x0C:0x01; Telephony 0x0B:0x01 or 0x07; Generic Desktop 0x01:0x08
  (multi-axis controller = knob).

Touch: per finger collection (usage 0x0D:0x22) read Tip Switch (0x0D:0x42, or In Range 0x33 on some
descriptors), optional Contact Identifier (0x0D:0x51 or Transducer Index 0x38), X (0x01:0x30) and
Y (0x01:0x31). Scale with the **descriptor's logical maxima**, not the display size:
`px = x * width / (logicalMaxX + 1)`. The Jaguar reports 5 bytes: bit 0 tip, X u16 LE, Y u16 LE, logical
0..32767, single touch, no report ID. Some cars report touches over the whole physical panel while the
picture covers part of it (`carlife-to-carplay` comment at `touchDevices`); log the extent and
descriptor on first contact. Convert level reports to down / move / up events; a report with tip = 0
after tip = 1 is the release.

Keys (decode usage → action, emit press and release edges):

| Usage | Action |
|---|---|
| Consumer 0xB0 / 0xB1 / 0xCD | Play / Pause / Play-Pause toggle |
| Consumer 0xB5 / 0xB6 | Next / Previous track |
| Consumer 0x223 / 0x224 | Home / Back (knob devices) |
| Telephony 0x20 | Hook switch (answer / hang up) |
| Telephony 0x21 / 0x26 | Flash / Drop |
| Telephony 0x2F | Mute |
| Telephony 0xB0–0xBB | dial pad 0–9, *, # |
| Generic Desktop 0x30 / 0x31 / 0x38 on a knob device | tilt X / tilt Y / wheel (relative, signed 8-bit) |
| Button page 0x09 usage 1 on a knob device | select |

Volume is handled by the car's amplifier; no volume usages are sent. Some cars declare a consumer
device and never send a report (steering-wheel keys go through iAP2 or not at all).
UNCONFIRMED-FORD: which devices SYNC 4 declares.

### 10.4 Commands the phone may send (`POST /command`, main control channel)

Envelope `{ type: <string>, params: { … } }`.

| `type` | `params` | Use |
|---|---|---|
| `modesChanged` | §9.2 | required |
| `hidSetInputMode` | `hidInputMode` (0 default, 1 character, 2 scrolling, 3 scrolling with characters, 4 dial pad), `uuid` | optional; tells a knob/touchpad device how to behave. `carlife-to-carplay` sends mode 0 for every device after the event channel opens, **on the event channel socket** (not the main control channel) and without waiting for the reply; `orangecar` never sends it. `catplay` sends its commands on the main control channel. UNCONFIRMED which channel a real iPhone uses; default: do not send |
| `duckAudio` / `unduckAudio` | `durationMs` (real), `volume` (real, dB −144…0) | ask the car to duck its own audio under an AltAudio prompt |
| `disableBluetooth` | `deviceID` (MAC string) | a real iPhone asks the car to drop its Bluetooth link to that phone when wired CarPlay starts. **Do not send**: our Bluetooth peer is the Pi, not the car |
| `suggestUI` | `urls` (array of strings) | optional |
| `iAPSendMessage` | `data` (data) | iAP2 over AirPlay; only with feature `iAPChannel` |

### 10.5 Commands the car sends (event channel)

| `type` | `params` | Required handling |
|---|---|---|
| `hidSendReport` | flat, §10.2 | input |
| `changeModes` | §9.3 | reply with status + state, then `modesChanged` |
| `requestUI` | `url?` | §9.5 |
| `forceKeyFrame` | `uuid?` | §8.5 |
| `requestSiri` | `siriAction`: 1 prewarm, 2 button down, 3 button up | steering-wheel voice button → start the local voice assistant or forward to the phone over HFP voice recognition (`AT+BVRA`); reply 200 |
| `setNightMode` | `nightMode` (bool) | switch UI theme |
| `setLimitedUI` | `limitedUI` (bool) | hide keyboards / long lists while driving |
| `updateViewArea` | `uuid`, `viewAreaIndex`, `animationDurationMillis`, `adjacentViewAreas?` | relayout to the new view area |
| `showUI` / `stopUI` | `uuid`, `url?` (`stopUI`: `uuid` only) | secondary display content. `showUI` is in `catplay/.../command_structs.rs`; `stopUI` is only documented in `DiPlay/docs/BYD_NAVIGATION.md` |
| `changeMapZoomLevel` | `zoomDirection` (int), `uuid` | optional |
| `duckAudio` | UNCONFIRMED keys (`DuckCommand`, `DuckVolume` seen on a Buick) | log |
| `iAPSendMessage` | `data` | only when `iAPChannel` enabled; otherwise reply 200 and ignore |
| `updateVehicleInformation`, `flushAudio`, `performHapticFeedback`, `hidSetReport`, `updateDisplayPanels`, `updateVocoderInfo`, `changeUIContext`, `uiAppearanceUpdate`, `mapAppearanceUpdate` | names only | reply 200, log |

Unknown `type`: reply 200 and log the full plist (`orangecar`). `catplay` and `carlife-to-carplay` reply
501 for unknown types; neither choice broke a session. An empty or unparsable body: reply 400.

---

## 11. Timing, audio transport, keepalives

### 11.1 Timing responder (UDP)

The car sends 32-byte requests to our `timingPort` (burst of 5, then one every 2–3 s on the Jaguar):

```
byte 0      0x80 (version 2)          byte 1   0xD2 request / 0xD3 response
bytes 2-3   0x0007 (length words − 1) bytes 4-7 RTP timestamp (ignored, 0)
bytes 8-15  origin NTP 32.32          bytes 16-23 receive      bytes 24-31 transmit
```

A request carries its send time in **transmit** (bytes 24..32). Reply to the datagram's source address:

```
80 D3 00 07 | 00 00 00 00 | origin = request.transmit | receive = now | transmit = now
```

`now` = monotonic clock + 2 208 988 800 s, 32.32 fixed point, big-endian. Validate only version bits,
type and length; drop anything else. Use an unconnected socket and reply with `sendto`.
(`orangecar/carplay/src/airplay/carplay_session.rs` `answer_time_ping`;
`catplay/.../clock/rtcp_timesync.rs`.)

### 11.2 Audio RTP (phone → car)

12-byte RTP header, then payload:

```
byte 0  0x80          byte 1  payload type = stream type (100/101/102), marker 0
bytes 2-3 sequence (BE, +1 per packet)   bytes 4-7 timestamp (BE, +frames per packet)
bytes 8-11 SSRC = 0
```

- PCM payload: interleaved 16-bit samples, **big-endian** (network order). Little-endian plays as noise.
- **352 frames per packet** for PCM: 1408 bytes at stereo, 704 at mono. Interval = 352 / rate
  (7.33 ms at 48 kHz, 14.67 ms at 24 kHz).
- Pace with an absolute schedule (next send time += interval), not relative sleeps. Stay within a few
  packets of real time; the receiver buffer is `audioLatencyMs` deep.
- Never stop the stream while it is set up: send zero samples when the source is silent.
- Initial sequence and timestamp: 0 is accepted (UNCONFIRMED whether random starts matter).
- Profile A/C: types 100 and 101 are plaintext (in profile C only types 96 and 102 are AES-128-CBC with
  the session key/IV, whole 16-byte blocks only, IV restarted per packet).
- Profile B: `RTP header (12) | ciphertext | tag (16) | nonce (8, LE counter)`; AAD = bytes 4..12 of the
  RTP header (timestamp and SSRC); 12-byte AEAD nonce = 4 zero bytes | the 8 nonce bytes; key = DataStream
  Output key for the stream's `streamConnectionID`; counter starts at 0 per stream. Max datagram 1500
  bytes; 1408 + 36 fits the link MTU.
  (`catplay/.../rtp/rtp_cipher_chacha.rs`; `carlife-to-carplay/.../AirPlaySender.kt` `sendAudioPacket`.)

Audio sync packets (optional; only `carlife-to-carplay` sends them, to the car's `controlPort`, every
1 s): 20 bytes `0x80 (|0x10 on the first) | 0xD4 | seq u16 | current RTP timestamp u32 | NTP u64 |
next RTP timestamp u32`. `orangecar` and `catplay` do not send them and audio plays. Implement behind a
switch, off by default. UNCONFIRMED necessity on any car.

Measured on the Jaguar: audio is heard ~250 ms after sending.

### 11.3 Microphone RTP (car → phone)

Arrives on the UDP `dataPort` we put in the SETUP with `input: true`. Same header, payload type = stream
type, big-endian 16-bit PCM at the negotiated mono rate, plaintext in profile A. Profile B: same layout
as §11.2, decrypt with the DataStream Input key, nonce taken from the trailing 8 bytes, AAD = RTP header
bytes 4..12 (this is exactly what the car-side `playport/.../MicrophonePacketizer.kt` produces; §6.4). Feed a jitter buffer of 40–60 ms; conceal gaps with silence. A real iPhone sends mic packets of
`rate × frameMillis / 1000` samples (`playport/.../MicrophonePacketizer.kt`); accept any packet size.

### 11.4 `/feedback`

`POST /feedback RTSP/1.0`, no body, on the main control channel: once right after the first stream is
up, then every **1 s** while any stream is open. With no stream open: every 10 s if there is no UDP
keepalive, not at all if there is one (`catplay/.../carplay_tx/transmitter_impl.rs` `feedback_due`).
Reply body (may be empty): `{ streams: [ { type, streamConnectionID, sr (real, measured sample rate),
sampleTime, timestamp, timestampRawNs } ] }`. `sr` near the nominal rate (47999) shows the car is
consuming audio; use it for diagnostics and optional drift trimming only.

### 11.5 Keepalives

| Channel | Payload | Interval |
|---|---|---|
| UDP to `keepAlivePort` | 4 bytes. `orangecar`: four zero bytes; `catplay` and `carlife-to-carplay`: 4 random bytes. Use zeros | 1 s (`orangecar`); 2 s and 10 s also seen. Use 1 s |
| Screen data TCP | opcode 2 or 5 frame | 1 s |
| Main control | `/feedback` | 1 s |
| iAP2 | no keepalive of its own; link ACKs only (spec 02) | — |

The car sends nothing back on the keepalive port.

### 11.6 Liveness and failure detection

End the session and return to `ADVERTISING` (§3.4) when any of these happens: TCP error or EOF on
control, event or screen sockets; a screen write blocked > 2 s; no reply to 3 consecutive `/feedback`
requests; the NCM netif disappears; the iAP2 link (spec 02) reports loss. The car never sends FIN/RST or
an in-band goodbye when it gives up; it goes silent and then drops USB.

---

## 12. Session state machine (implementation contract)

```
Idle
  └─(iAP2 ready + netif up)→ Advertising
Advertising ─(trigger §3.4)→ Connecting
Connecting: timing socket → TCP → [pairing] → SETUP → /info → events → keepalive
  ├─ ok → Negotiated
  └─ fail → Backoff(1 s) → Advertising
Negotiated: RECORD → modesChanged → ScreenSetup
ScreenSetup ─ok→ Streaming            (audio setup runs concurrently, may fail without ending the session)
Streaming:
  sub-state screen:  Owned | BorrowedByCar | OwnedByCar
  sub-state audio:   None | Media | Telephony | Speech | Alert, × {Owned, BorrowedByCar}
  events: car commands (§10.5), local call/assistant events (§9.6), encoder frames, timers (§11)
  └─ any fatal (§11.6) → Closing
Closing: stop encoder → close data sockets → TEARDOWN (best effort, 500 ms) → close all → Advertising
```

Per-session state to hold: car address + scope, chosen profile, `shared` secret, cipher counters per
channel, `/info` snapshot, event/keepalive/timing ports, per-stream
`{type, streamConnectionID, dataPort, cipher state, seq, timestamp}`, modes state, HID layouts by uuid.

Concurrency rules:

- One writer task per socket. The control channel needs a CSeq → waiter map.
- Audio SETUP must never block video; HID handling must never block on RTSP round-trips.
- Encoder → sender queue is bounded and drops to the next IDR on overflow.

---

## 13. Fixed identity constants

| Item | Value | Where |
|---|---|---|
| `User-Agent` | `AirPlay/566.25.21` | every RTSP request |
| `sourceVersion`, mDNS `srcvers` | `566.25.21` | must match the User-Agent |
| `osVersion` / `osBuildVersion` | `15.0.2` / `19A404` | SETUP |
| `model` | `iPhone8.1` | SETUP |
| mDNS `_device-info` model | `D84AP` | announcement |
| Pair-setup PIN | `3939` | SRP password |
| Default AirPlay port | 7000 | fallback only |
| Screen `latencyMs` | 25 | screen SETUP |
| PCM frames per packet | 352 | audio RTP |
| NTP–Unix offset | 2 208 988 800 s | timing, video timestamps |

A newer identity (`925.5.1`, iOS `26.0.1` build `23A355`, `iPhone16,2`) is present but commented out in
`catplay/.../common/mod.rs`; all working senders present as iOS 15. UNCONFIRMED whether a newer receiver
changes behaviour based on `sourceVersion`.

---

## 14. Binary plist requirements

Encoder: dict, array, ASCII and UTF-16 strings, integers (1/2/4/8 bytes; 8-byte two's complement for
negatives and for `streamConnectionID`), reals (64-bit), booleans, data. Decoder: all of those plus
tolerant typed accessors (§5.6 parsing rule), duplicate keys (last wins), 1- to 8-byte offset and
reference sizes, bounds checks on every offset and count, and a recursion limit. Reject documents larger
than 1 MiB. XML plists are not used on the wire.

---

## 15. Bring-up checklist and first-contact logging

On the first connection to a new car, write to the log (redact nothing; the file stays on the device):

1. The `_airplay._tcp` TXT record and SRV port.
2. The iAP2 identification message lists, especially whether `0x4301` is declared (spec 02).
3. Status and body of the first SETUP reply.
4. The complete `/info` plist (strip `oemIcon*` image data).
5. Every `hidDescriptor` in hex, and the first 8 reports per device.
6. Every distinct command `type` received, with its plist, once.
7. Timing of each bootstrap step.

Test without a car: build a loopback receiver stub that implements §4–§8 from the car side (accept SETUP,
serve a canned `/info`, open event/data ports, decrypt video with §8.3, send `changeModes` and
`hidSendReport`). Known-answer tests required before going to the car: AES stream key vector (§8.3),
HKDF and ChaCha framing round trip, TLV8 fragmentation, RTCP timing reply bytes, bplist round trip with
string-typed numbers, `AirPlay-Receiver-Device-ID` decimal ↔ MAC (`963347909223` ↔ `00:E0:4C:02:8A:67`).

---

## 16. Consolidated list of UNCONFIRMED items

| # | Item | Impact | Mitigation |
|---|---|---|---|
| 1 | Everything about Ford SYNC 4: `srcvers`, features, port, pairing enforcement, start trigger, display size, view areas, audio formats, HID devices | high | runtime negotiation everywhere; first-contact logging (§15) |
| 2 | Whether SYNC 4 needs iAP2 `CarPlayAvailability`/`CarPlayStartSession` or accepts the legacy fallback after `IdentificationRejected` | high | implement both strategies (§3.4) |
| 3 | Effect of `supportsMutualAuthentication` in `CarPlayStartSession`; whether any modern receiver authenticates the phone beyond HomeKit pairing | high | none known; no reference needed an Apple secret |
| 4 | SRP byte forms are now specified from two agreeing references (§6.2) but our implementation is untested | medium | known-answer test against a second implementation |
| 5 | DataStream **Input** key for paired microphone audio: confirmed from the car side (`playport`), never exercised by a sender on a production head unit | low | verify on the stub and on the car; profile A has plaintext mic |
| 6 | RECORD position relative to stream SETUPs; `SETUP /setup` vs `SETUP /` | medium | config switches (§5.2, §4.1) |
| 7 | Telephony, speechRecognition and alert streams on a real car | medium | bench-tested only in `orangecar` |
| 8 | Initial screen sync trick (2/2 then 1/1) | low | off switch |
| 9 | VideoConfig extra header fields and keyframe flag byte in paired sessions | low | fallback variant (§8.1) |
| 10 | Audio sync packets (0xD4) necessity | low | off by default |
| 11 | Prefix-less string numbers in `/info` (hex or decimal) | low | log raw values |
| 12 | Session-level TEARDOWN (`TEARDOWN /`, no body): two references agree, not tested on a legacy receiver | low | best effort; power cut is the normal end |
| 13 | Whether a session survives indefinitely without a screen stream | low | keep the stream open when the car borrows |
| 14 | AAC/OPUS RTP payload encapsulation, BufferedAudio (103) transport | low | PCM only in v1 |
| 15 | NetworkManager recipe to leave the NCM netif unmanaged on Raspberry Pi OS Trixie | medium | verify on the Pi; systemd-networkd recipe is known from `orangecar` |
| 16 | H.264 colour matrix, multi-slice acceptance, profile above Baseline on SYNC 4 | low | start with constrained baseline, single slice |

---

## Verification notes

Independent check of this document against the reference trees (`catplay`, `orangecar`,
`carlife-to-carplay`, `playport`, and `DiPlay` for one command). Every table of constants, key name,
byte layout and direction below was compared with at least two references where two exist.

### Confirmed by two or more independent references

- Roles and directions (§1): phone dials control, event and screen-data TCP; car sends `POST /command`
  on the event socket; car sends timing `0xD2` to the phone's `timingPort` (`orangecar`, `catplay`
  `TimingServer`, `playport` `openTiming`).
- Key names and directions (§6.4): phone writes with `Control-Write-…`, reads with `Control-Read-…`;
  on the event channel the phone writes with `Events-Read-…` and reads with `Events-Write-…`
  (`catplay` `EventsServer` with `server = true`, `carlife-to-carplay` line building the event
  `ControlCipher`, `playport` car side mirrored). Stream keys: `DataStream-Salt<unsigned decimal id>`,
  Output = phone → car, Input = car → phone.
- Encrypted RTSP framing, RTP ChaCha packet layout, AAD = RTP bytes 4..12, trailing 8-byte LE nonce
  (`catplay`, `carlife-to-carplay`, `playport`).
- Screen header layout, opcodes, flags, keepalive opcode 5 stats keys and the f32 at offset 124
  (`catplay`, `orangecar`, `carlife-to-carplay`).
- AES-CTR screen key derivation with a zero session key under `et = 1` (`catplay`, `orangecar`).
- Timing packet layout and reply rule (origin = request's transmit field) (`catplay`, `orangecar`,
  `carlife-to-carplay` `NtpClock`).
- Pair-setup / pair-verify TLV types, states, HKDF salts and infos, nonce labels, signature inputs
  (`catplay_hap`, `carlife-to-carplay` `PhonePairing.kt`, `playport` `PairSetup.kt`/`PairVerify.kt`).
- `modesChanged` / `changeModes` enums and shapes, `hidSendReport` being flat, `requestSiri` actions,
  stream type numbers, audio format bits, controller feature strings, feature bits 37/38, the
  `AirPlay-Receiver-Device-ID` decimal encoding, iAP2 `0x4300`/`0x4301` parameter ids.
- PCM is big-endian on the wire in both directions (`orangecar`, `playport` `toWirePcm`).

### Where the references disagree

| Topic | References | What this spec does |
|---|---|---|
| Path of the first SETUP | `orangecar`, `catplay`: `/setup`; `carlife-to-carplay`: `/` | `/setup` by default, toggle (§4.1) |
| `Content-Length` on bodyless requests | `orangecar`: omitted; `carlife-to-carplay`: `Content-Length: 0` | omit, toggle (§4.1) |
| Maximum encrypted control block | `orangecar` 1024; `catplay` sends up to 1422 and rejects more; `carlife-to-carplay`, `playport` 16384 | send ≤ 1024, accept ≤ 16384 (§6.5) |
| `X-Apple-HKP` value | `orangecar`, `catplay`: 2; `carlife-to-carplay`: 3 (its comments say established senders use 2) | 2 |
| Pairing after a refused SETUP | `orangecar`: new TCP connection; `catplay`: same connection | new connection (§5.2) |
| RECORD position | `orangecar`: before `modesChanged` and stream SETUPs; `carlife-to-carplay`: after screen SETUP and again after audio SETUP; `catplay` forwards whatever its upstream phone does | config switch (§5.2) |
| First `modesChanged` | `orangecar`: phone owns both (optionally 2/2 first); `carlife-to-carplay`: declares the car as owner, then claims after the streams exist | phone owns both, toggle |
| Car `Take` request | `orangecar` refuses with `{status: 1}`; `catplay` evaluates priority against the stored constraints; `carlife-to-carplay` accepts | accept (§9.3) |
| Car `Untake` result | `orangecar`: phone owns; `catplay`: resource unclaimed | phone claims 1/1 (§9.3) |
| Unknown command reply | `orangecar`: 200; `catplay`, `carlife-to-carplay`: 501 | 200 |
| UDP keepalive | `orangecar`: 4 zero bytes every 1 s; `catplay`: 4 random bytes every 10 s; `carlife-to-carplay`: 4 random bytes every 2 s | zeros, 1 s |
| `hidSetInputMode` | `carlife-to-carplay`: sent on the event socket; `catplay`: main control channel; `orangecar`: never | not sent (§10.4) |
| Timing requests from the phone | `carlife-to-carplay` also sends `0xD2` to the car's `timingPort` and steers its own clock; `orangecar`, `catplay` only answer | only answer (§11.1) |
| Timing clock base | `orangecar`: monotonic + NTP offset; `carlife-to-carplay`: wall clock in NTP form | monotonic + offset |
| VideoConfig header | `catplay`, `orangecar`: flags `0x04`, size at 16/20 only; `carlife-to-carplay`: `0x16 0x01`, NTP at 8, size repeated at 40/44 and 56/60, keyframe byte 5 = `0x10` | minimal form, variant as fallback (§8.1) |
| Audio `streamConnectionID`, latency, `spf` | `orangecar`: 0, 100 ms, no `spf`; `carlife-to-carplay` (paired): random, 250 ms PCM, `spf` sent | per profile (§7.4) |
| `deviceID` vs `macAddress` | `orangecar`: same value; `catplay`: two different MACs; `carlife-to-carplay`: same value, `macAddress` upper-cased; `playport` reads `deviceID` as the phone's Bluetooth MAC and `macAddress` as its Wi-Fi MAC | same generated MAC for both (§5.3) |
| HID array fields | `orangecar`: value maps to the usage list starting at Logical Minimum; `carlife-to-carplay` `HidKeys`: value is a zero-based index with 0 = nothing | Logical Minimum rule, as in the USB HID specification (§10.3) |
| `model` string | `orangecar`, `catplay`: `iPhone8.1`; `carlife-to-carplay`: `iPhone14,2` | `iPhone8.1` |
| Prefix-less numeric strings in `/info` | `catplay` test: decimal; `carlife-to-carplay`: hex | `0x` → hex, else decimal, log raw (§5.6) |

### Corrections made during verification

1. §4.1: default path of the first SETUP changed from `/` to `/setup` (two better-tested references use
   it; the earlier text attributed `/setup` to `orangecar` only).
2. §6.5: the 1024-byte block limit applied to both directions; a receiver built that way would fail
   against a car that sends larger blocks. Now send ≤ 1024, accept ≤ 16384.
3. §6.2: SRP byte forms were marked UNCONFIRMED; they are now written out from two agreeing
   references.
4. §6.4, §11.3: the microphone Input key was marked UNCONFIRMED; it is confirmed from the car side.
5. §7.5: session-level TEARDOWN form was marked UNCONFIRMED; now specified (no body).
6. §10.4: `hidSetInputMode` was listed as a main-control-channel command with `carlife-to-carplay` as
   the example; that reference sends it on the event socket.
7. §10.5: `stopUI` had no source; it comes from `DiPlay` documentation only.
8. §4.1, §4.4, §3.3, §9.3: added the `Content-Length` difference, phone-originated requests on the event
   socket, the 404 rule for a missing device-id header, and the Untake difference.

No error was found in role or direction (phone vs car) or in endianness.

### Still UNCONFIRMED after verification

- Everything specific to Ford SYNC 4 (no reference has touched one): start trigger, pairing
  enforcement, `/info` contents, HID devices, audio formats, display size and view areas.
- Whether a modern receiver authenticates the phone beyond HomeKit pairing, and the effect of
  `supportsMutualAuthentication` in `CarPlayStartSession`. `catplay` only logs a received `0x4301`
  (marked TODO); no reference starts a wired session from it.
- What a real iPhone sends for: the first SETUP path, RECORD position, `hidSetInputMode` channel, video
  frame header bytes 5 and 7, and whether it puts `Content-Length: 0` on bodyless requests.
- Telephony, `speechRecognition` and `alert` streams from a sender on a production car (bench-tested in
  `orangecar` only); AltAudio (type 101) from any sender reference.
- Profile C (`/auth-setup` with `et = 16`) end to end: `catplay` has the code path disabled by default
  and `orangecar`'s car answers 403.
- The 32–2000 ms clamp for `audioLatencyMs` (§7.4): no source was found for the bounds; `catplay` only
  states that 32 ms is unstable and enforces a 250 ms minimum for legacy AirPlay audio.
- AAC / OPUS payload encapsulation, BufferedAudio (103), HEVC config body, type-130 data stream (which is
  keyed by a `seed` field, not `streamConnectionID`, in `playport`).
- Whether the session survives with no screen stream, the initial screen-sync trick, and the audio sync
  packet (`0xD4`) necessity: unchanged from §16.
- The NetworkManager recipe for leaving the NCM interface unmanaged on Raspberry Pi OS Trixie.
