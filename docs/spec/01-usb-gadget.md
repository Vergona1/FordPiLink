# 01 — USB device side: presenting as an iPhone, role switch, and the host hand-off

Status: specification for implementers. Written from a read-only study of the reference projects
plus the Raspberry Pi kernel tree (`rpi-6.12.y`) and docs.rs. Nothing here was run on hardware.

Conventions:

- **UNCONFIRMED** marks anything inferred, not measured in a reference, or not verified for the
  Raspberry Pi 5 / Ford SYNC 4.
- "ref:" lines cite where a fact was learned. Paths are relative to the reference checkout root
  (`orangecar/…`, `catplay/…`, `DiPlay/…`). `rpi-linux:` means the `raspberrypi/linux` tree, branch
  `rpi-6.12.y`.
- Control requests are written `bmRequestType bRequest` in hex, e.g. `40 51`.
- All multi-byte USB fields are little-endian.

---

## 0. The one fact that reshapes this subsystem

**Wired CarPlay is not "a gadget with an iAP2 interface and an NCM interface".** It is a two-phase
protocol with a USB role reversal in the middle:

| Phase | Pi's USB role | Car's USB role | What is on the wire |
|---|---|---|---|
| A. Device phase (0.2 s to ~30 s) | **device** (gadget), looks like an iPhone | host | Enumeration, a HID report descriptor read, three Apple vendor requests. No iAP2, no network. |
| B. Role switch (~10 ms to ~1 s) | device to **host** | host to device | Car sends `40 51 wValue=1`. Pi ACKs, drops off the bus, turns its controller into a host. |
| C. Host phase (the whole drive) | **host** | **device** | The *car* enumerates as a composite device with a vendor iAP2 bulk interface (`FF/F0/00`) and a CDC-NCM function (`02/0D/00` + `0A/00/01`). Pi drives it with a userspace bulk transport and the kernel `cdc_ncm` host driver. |

Consequences for the design:

1. The gadget the Pi creates never carries iAP2 bulk or NCM traffic in the CarPlay path. The Pi does
   **not** instantiate `f_ncm`. The NCM function and its MAC address string belong to the car.
2. The Pi's USB-C controller must be able to switch from peripheral to host **at runtime, under
   software control, in well under a second**, while the car keeps supplying VBUS.
3. The same physical port is both the Pi's only power input and the link whose role flips. See
   section 9; this is the largest open risk of the whole project.

ref: `orangecar/docs/protocol.md` sections 0, 1, 2; `orangecar/carplay/src/host/mod.rs` (module doc);
`orangecar/kernel/README.md` (first paragraph); `catplay/usb/catplay_iap2_usb_host/g_iphone/gadget/iphone_dev.c`
(`iphone_dev_role_switch_work`); `catplay/usb/catplay_iap2_usb_gadget/src/accessory_gadget.rs` (the
car-side mirror: sends power capability, then role switch, then starts its own iAP2+NCM gadget).

---

## 1. Device identity (phase A)

### 1.1 Device descriptor

| Field | Value | Notes |
|---|---|---|
| `bcdUSB` | `0x0200` written in configfs, **but the value on the wire is chosen by the kernel, not by us** | libcomposite overwrites `bcdUSB` when it answers GET_DESCRIPTOR(DEVICE): `0x0320` at SuperSpeed, `0x0210` when the UDC is SuperSpeed-capable but linked at high speed, otherwise `0x0201` if the UDC is `lpm_capable` (or WebUSB is on), else `0x0200`. A BOS descriptor is served only in the first three cases. orangecar's RK3588 dwc3 is SuperSpeed-capable, hence its `0x0210` + BOS, which the Jaguar read. catplay declares `0x0210` and its bundled composite core has the same override. **The Pi 5's dwc2 is high-speed only, so the Pi will show `0x0201` + BOS (if dwc2 reports LPM) or `0x0200` and no BOS; it cannot show `0x0210` through libcomposite.** Whether SYNC 4 cares is UNCONFIRMED; log what `lsusb -v` shows on the bench (section 10). |
| `bDeviceClass/SubClass/Protocol` | `00/00/00` | Class is per interface. |
| `bMaxPacketSize0` | `64` (`0x40`) | |
| `idVendor` | `0x05AC` | Apple. |
| `idProduct` | `0x12A8` | iPhone (Lightning-era PID; both references use it). |
| `bcdDevice` | `0x1001` (orangecar) | catplay uses `0x1602`. orangecar's value matches a captured commercial dongle (CarlinKit CPC200) and a published iPhone dump. Use `0x1001`; make it configurable. |
| `iManufacturer` | index 1 = `Apple Inc.` | |
| `iProduct` | index 2 = `iPhone` | |
| `iSerialNumber` | index 3 = serial, see 1.2 | |
| `bNumConfigurations` | `4` | Mandatory, see 1.3. |
| Speed | **High speed (480 Mbit/s) is mandatory** | Never write `max_speed` = full-speed. With a full-speed link the Jaguar stayed in *addressed* and never sent SET_CONFIGURATION. |

ref: `orangecar/carplay/src/usb/gadget.rs` (`DEVICE_ATTRS`, `DEVICE_STRINGS`);
`orangecar/docs/protocol.md` 1.1; `catplay/usb/catplay_iap2_usb_host/g_iphone/gadget/configs.h`
(`iphone_device_desc`); `rpi-linux: drivers/usb/gadget/composite.c` (`composite_setup`, GET_DESCRIPTOR
device/BOS cases) and the same lines in `catplay/.../g_iphone/gadget/libcomposite/composite.c`.

### 1.2 Serial number

- Format: 40 ASCII hex characters (iPhone UDID style). catplay's default is a 40-character string
  of the newer `00008130…` shape and notes that a real modern iPhone sends 24 characters followed by
  16 NUL bytes, which libcomposite cannot express, and that "no head unit seems that strict".
  orangecar notes the commercial dongle used a 17-character serial. So length is **not** known to
  matter. UNCONFIRMED for SYNC 4.
- Lifecycle: generate 20 random bytes once, hex-encode, persist (e.g. `/var/lib/<app>/usb_serial`,
  written atomically: temp file, fsync, rename). Reuse it on every boot so the car sees one stable
  "phone".
- Provide an override (env/config) to pin a serial, and an opt-in "rotate serial" action. Reason:
  the Jaguar latched a serial that had failed repeatedly into "never offer CarPlay"; a fresh serial
  cleared it. Rotation must be **off by default** (unmeasured benefit, and a working car should keep
  one identity).
- catplay also publishes string index 4 = serial + `-R`. Purpose unknown. UNCONFIRMED whether any
  head unit reads it. Not required.

ref: `orangecar/carplay/src/usb/gadget.rs` (`device_serial`, `rotate_serial_for_next_attempt`);
`orangecar/docs/protocol.md` 7.3; `catplay/.../g_iphone/gadget/strings.h`.

### 1.3 String descriptor table

Language ID `0x0409` only. Target index layout (what a real iPhone shows, per catplay's table):

| Index | String |
|---|---|
| 1 | `Apple Inc.` |
| 2 | `iPhone` |
| 3 | serial |
| 4 | (real device: serial + `-R`; orangecar: pad string `Apple Mobile Device`) |
| 5 | `PTP` (iConfiguration of config 1) |
| 6 | `iPod USB Interface` (config 2) |
| 7 | `PTP + Apple Mobile Device` (config 3) |
| 8 | `PTP + Apple Mobile Device + Apple USB Ethernet` (config 4) |
| later | `Apple USB Multiplexor` (iInterface of the `FF/FE/02` interface); catplay also has `AppleUSBEthernet`, `PTP` as interface strings |

With configfs the kernel assigns string ids at bind time in this order (kernel-verified,
`configfs_composite_bind`): manufacturer, product, serial, then custom string groups; **then, for
each configuration in turn, that configuration's name followed immediately by the strings of every
function linked into it**. Configuration names and function strings are therefore interleaved, not
grouped. orangecar creates one custom string group (`strings/0x409/pad/s`) purely to push config 1's
name to index 5, and that is the only index of the table above that the configfs route reproduces:

| String | Real iPhone / catplay | configfs + FunctionFS (this design) |
|---|---|---|
| config 1 name | 5 | 5 |
| FunctionFS c1 string (`Apple USB Multiplexor`, unused by c1) | - | 6 |
| config 2 name | 6 | 7 |
| `f_uac1` strings, then FunctionFS c2 string | - | 8 and up |
| config 3 name, config 4 name | 7, 8 | later still (exact values depend on how many strings `f_uac1` registers) |

Only a kernel function driver with a fixed string table (catplay's approach) gives the exact
indices. The pad group needs a kernel with configfs custom gadget strings (present in 6.12;
`rpi-linux: drivers/usb/gadget/configfs.c`). Treat a failure to create it as a warning, not an
error. Whether index placement matters to any car is UNCONFIRMED (orangecar marks it "unverified",
and orangecar's working Jaguar sessions had the interleaved layout).

ref: `orangecar/carplay/src/usb/gadget.rs` (`PAD_STRING*`, `create_pad_string`);
`catplay/.../g_iphone/gadget/strings.h`.

### 1.4 The four configurations

All four: `bmAttributes = 0xC0` (bit 7 is the reserved always-one bit, bit 6 is self-powered; remote wakeup clear), `bMaxPower = 250` (500 mA; write
`MaxPower=500` in configfs). The car reads all four and (Jaguar) selects configuration 2.

A single-configuration gadget, a full-speed-only gadget, and a gadget exposing one vendor
`FF/FF/00` "iAP Interface" all **failed to receive the role-switch request** in orangecar's tests.
catplay's kernel module is described by its author as built for "headunits that perform extremely
deep USB heuristics". Implement the full layout.

Endpoint sizes: bulk 64 (FS) / 512 (HS); interrupt 64.

**Config 1 — `PTP`** (1 interface, wTotalLength 39 on a real device)

| IF | alt | class/sub/proto | Endpoints (real-device addresses) |
|---|---|---|---|
| 0 | 0 | `06/01/01` (still image / PTP) | bulk OUT `0x02`, bulk IN `0x81`, interrupt IN `0x83` (mps 64; bInterval 10 per catplay, 8 FS / 7 HS per orangecar) |

**Config 2 — `iPod USB Interface`** (3 interfaces, wTotalLength 149 on a real device)

| IF | alt | class/sub/proto | Contents |
|---|---|---|---|
| 0 | 0 | `01/01/00` AudioControl | CS AC header (bcdADC 1.00, wTotalLength 30, bInCollection 1, baInterfaceNr 1); Input Terminal id 1, type `0x0201` (microphone), assoc 2, 2 channels, wChannelConfig 3; Output Terminal id 2, type `0x0101` (USB streaming), assoc 1, source 1 |
| 1 | 0 | `01/02/00` AudioStreaming | no endpoints |
| 1 | 1 | `01/02/00` AudioStreaming | AS general (terminal link 2, delay 1, format PCM); Format Type I (2 ch, 2-byte subframe, 16 bit, 9 discrete rates: 8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000); isochronous IN `0x81`, 9-byte audio endpoint descriptor, mps 192, bInterval 4; CS endpoint `07 25 01 01 00 00 00` |
| 2 | 0 | `03/00/00` HID | HID descriptor `09 21 11 01 00 01 22 D0 00` (bcdHID 1.11, one report descriptor, 208 bytes); interrupt IN `0x83`, mps 64 (bInterval 1 per catplay) |

**Config 3 — `PTP + Apple Mobile Device`** (2 interfaces, wTotalLength 62)

| IF | alt | class/sub/proto | Endpoints |
|---|---|---|---|
| 0 | 0 | `06/01/01` | as config 1 |
| 1 | 0 | `FF/FE/02` (usbmux), iInterface `Apple USB Multiplexor` | bulk OUT `0x04`, bulk IN `0x85` |

**Config 4 — `PTP + Apple Mobile Device + Apple USB Ethernet`** (3 interfaces, wTotalLength 117)

| IF | alt | class/sub/proto | Endpoints |
|---|---|---|---|
| 0 | 0 | `06/01/01` | as config 1 |
| 1 | 0 | `FF/FE/02` | as config 3 |
| 2 | 0 | `FF/FD/01` (Apple USB Ethernet) | none |
| 2 | 1 | `FF/FD/01` | bulk IN `0x86`, bulk OUT `0x05` |
| 2 | 2 | `FF/FD/01` | same pair again (real device and catplay only; cannot be expressed in FunctionFS, see 3.3) |

None of these interfaces carries data in the CarPlay path. They exist to be read. The PTP, usbmux
and Apple-Ethernet endpoints may be left unserviced (no reads/writes on their endpoint files).

ref: `orangecar/carplay/src/usb/ffs.rs` (`ptp`, `ipod_usb*`, `apple_mobile_device`, `apple_ethernet`,
`CONFIGS`); `orangecar/docs/protocol.md` 1.2; `catplay/.../g_iphone/gadget/interfaces.h`,
`interfaces_audio.h`, `configs.h`.

### 1.5 The HID report descriptor (config 2, interface 2)

208 bytes, identical in both references (orangecar copied it from a commercial dongle in iPhone
mode; catplay embeds the same bytes). It can be generated:

1. Header (14 bytes): `06 00 FF` (usage page 0xFF00), `09 01` (usage 1), `A1 01` (collection
   application), `75 08` (report size 8), `26 80 00` (logical maximum 128), `15 00` (logical minimum 0).
2. For each **Input** report, in order, emit `09 01`, `85 <id>`, the count item, `82 02 01`.
   Ids `0x01..0x0C` with counts 5, 9, 13, 17, 25, 49, 95, 193, 257, 385, 513, 767.
3. For each **Output** report emit `09 01`, `85 <id>`, the count item, `92 02 01`.
   Ids `0x0D..0x15` with counts 5, 9, 13, 17, 25, 49, 95, 193, 255.
4. Count item: `95 <n>` when n <= 255, else `96 <n lo> <n hi>`.
5. Trailer: `C0`.

Length check: 14 + 8x9 + 4x10 + 9x9 + 1 = 208. The implementation must carry a unit test asserting
length 208 and the first/last bytes (`06 00 FF …  92 02 01 C0`).

The count is the number of bytes after the report id (one link-control byte plus payload). These are
the iAP2-over-HID transport reports. The CarPlay path only needs the descriptor to be *served*; no
HID report traffic is required before the role switch. An older 96-byte descriptor (4 Input / 5
Output reports) was also sufficient on the Jaguar.

ref: `orangecar/carplay/src/usb/ffs.rs` (`HID_REPORT`, `hid_desc`); `orangecar/carplay/src/usb/hid_iap2.rs`
(`INPUT_REPORTS`); `orangecar/docs/protocol.md` 1.3; `catplay/.../g_iphone/gadget/hid.h`.

---

## 2. Control requests in the device phase

### 2.1 Request table

| bmRequestType | bRequest | wValue | wIndex | wLength | Meaning | Required answer |
|---|---|---|---|---|---|---|
| `21` | `0A` | 0 | HID interface | 0 | HID SET_IDLE | ACK (zero-length status) |
| `81` | `06` | `0x2200` | HID interface | 96 / 34 / 512 seen | GET_DESCRIPTOR(HID report) | first `min(wLength, 208)` bytes of the report descriptor |
| `C0` | `53` | 0 | 0 | 4 | **Apple "capabilities": can you role-switch / do CarPlay?** | **`01 00 00 00`** (truncate to wLength) |
| `40` | `40` | see 2.2 | see 2.2 | 0 | Apple power/charging capability offered by the accessory | ACK |
| `40` | `51` | **1** | 0 | 0 | **Role switch: "become USB host" (CarPlay)** | **ACK first, then start phase B** |
| `40` | `51` | 0 | 0 | 0 | "Stay a USB device" (Jaguar sends it when the driver picks the non-CarPlay option on its chooser) | ACK, log, stay put. Do **not** soft-reconnect. |
| `A1` | `01` | report type/id | HID interface | n | HID GET_REPORT | n zero bytes |
| `21` | `09` | report type/id | HID interface | n | HID SET_REPORT | read the data stage (it carries iAP2-over-HID; ignore unless that optional path is built) |
| `C0` | `45` | 0 | 0 | 1 or 4 | usbmuxd GET_MODE | orangecar answers 1 byte `01` (inferred, never seen from the car). DiPlay's notes say a real iPhone returns 4 bytes `03 03 03 00` initially (3 bytes on iOS 12/15). Answer `03 03 03 00` truncated to wLength. UNCONFIRMED. |
| `C0` | `52` | 0 | 4 | 1 | usbmux "set mode" used by non-certified host-mode receivers (not by certified cars) | Stall. UNCONFIRMED that no car sends it. |
| `C0`/`40` | `33` | | | | Android Open Accessory probe (some head units try it) | Stall |
| any other IN | | | | | | Stall |
| any other OUT | | | | | | read the data stage / zero-length status (i.e. ACK). catplay stalls unknown requests instead; either is defensible. Prefer **stall for unknown vendor OUT**, ACK for class OUT. UNCONFIRMED which is closer to a real iPhone. |

Sequence measured on the Jaguar (configuration 2 selected): SET_IDLE, GET_DESCRIPTOR(HID report),
`C0 53`, `40 40`, GET_DESCRIPTOR(HID report) again, `40 51 wValue=1`.

The **minimum** that produced `40 51` there: four iPhone-style configurations at high speed; the HID
interface in config 2 with its report descriptor served; `C0 53` answered `01 00 00 00`; `40 40` ACKed.

Vendor requests use the **device** recipient. Some head units send them **before selecting any
configuration** (catplay's `req_match` comment). The gadget must therefore receive
device-recipient requests, and also requests arriving in configuration 0. See 3.2.

`40 51` and `wValue`: orangecar switches only on `wValue == 1` and treats `wValue == 0` as "stay a
device" (measured on the Jaguar). catplay's car side sends 1 for CarPlay and 0 otherwise, which
agrees, but catplay's phone-side kernel function does **not** look at `wValue` at all: any vendor
request with `bRequest 0x51` starts the role switch, and it also ignores direction and recipient
(it matches on request type = vendor and `bRequest` only). Follow orangecar: require
`bmRequestType == 0x40`, `bRequest == 0x51`, `wValue == 1`. Likewise catplay answers `0x53` and
`0x40` for any vendor request with that `bRequest`; orangecar answers `0x53` only when the direction
bit is IN.

Answering `C0 53` with `00 00 00 00` hides CarPlay (the Jaguar then ran iAP2 over HID with the
board still a device). Useful only as a diagnostic switch.

ref: `orangecar/carplay/src/usb/ffs.rs` (`classify`, `VENDOR_IN_REPLIES`, `handle_event`, tests);
`orangecar/docs/protocol.md` 1.5; `catplay/.../g_iphone/gadget/f_iphone.c` (`f_iphone_setup`,
`f_iphone_req_match`); `catplay/usb/catplay_iap2_usb/src/host/gadget_client.rs` (the car-side
senders); `DiPlay/shared/src/main/java/com/shilapi/xcertplay/transport/IphoneUsbHost.kt` (0x52/0x45).

### 2.2 The `40 40` power request — two readings

- orangecar measured `wValue=500 (0x01F4)`, `wIndex=1000 (0x03E8)` and reads it as "500 mA / 1000 mA".
- catplay's device side logs "offered: `wValue + 500` mA", and its car side sends
  `wValue = wIndex = (mA - 500)`.

The two interpretations disagree. The value is informational only for us: ACK it and log both
fields. Do not derive power policy from it. UNCONFIRMED semantics.

### 2.3 Timing facts (Jaguar; SYNC 4 UNCONFIRMED)

| Event | Time |
|---|---|
| Car configures the gadget after bind | ~0.4 s (car awake); ~2.5 s after car power-on (cold) |
| `C0 53` to `40 51`, car awake | 0.7–1.3 s (one table says ~170 ms after configuration) |
| `40 51` on a cold start | **22–27 s after car power-on, on the same enumeration, with no traffic in between** |
| CarlinKit's delay between ACK of `40 51` and flipping to host | 10 ms default, 0–1000 ms range, 100 ms for one Kenwood unit |
| Car re-enumerates as a device after the flip | 0.55 s or 1.1 s (bimodal) |
| Car gives up if no iAP2 SYN\|ACK after it enumerates | ~4 s |

ref: `orangecar/docs/protocol.md` 1.5, 7.2; `orangecar/carplay/src/usb/ffs.rs` (`ROLE_SWITCH_GRACE` doc);
`orangecar/carplay/src/host/mod.rs` (`role_switch_delay_ms`, `CAR_ENUM_*`).

### 2.4 "Re-presenting" policy (the role-switch latch)

If the car configured us but never sends `40 51`:

- Do **nothing** for 45 s after the UDC state became `configured` (`ROLE_SWITCH_GRACE`). On a cold
  start the car is still booting its CarPlay service; re-enumerating inside that window wedged the
  Jaguar's CarPlay stack until the head unit reset its own bus.
- After the grace period, re-present: write `disconnect` to `/sys/class/udc/<udc>/soft_connect`,
  wait 1000 ms, write `connect`. Keep the gadget and every ep0 fd open across it.
- Back off: wait = `min(grace * 2^attempt, 60 s)` between re-presentations, forever.
- Grace must be configurable (min 500 ms).

ref: `orangecar/carplay/src/usb/ffs.rs` (`capture_blocking`, `represent_wait`);
`orangecar/carplay/src/usb/gadget.rs` (`soft_reconnect`); `orangecar/docs/protocol.md` 7.3, 7.4.

---

## 3. Building the gadget on Linux (configfs + FunctionFS)

### 3.1 Why FunctionFS, and why one instance per configuration

The four configurations are needed only for their descriptors and for ep0. FunctionFS lets
userspace supply arbitrary interface/endpoint descriptors and handle ep0 requests. Each FunctionFS
instance can be linked into exactly one configuration, so there are four instances.

configfs tree (gadget name is free; `G` below):

```
/sys/kernel/config/usb_gadget/G/
  idVendor=0x05ac idProduct=0x12a8 bcdDevice=0x1001 bcdUSB=0x0200
  bDeviceClass=0x00 bDeviceSubClass=0x00 bDeviceProtocol=0x00 bMaxPacketSize0=0x40
  strings/0x409/{manufacturer,product,serialnumber}
  strings/0x409/pad/s                      (optional, best effort)
  functions/ffs.c1 … ffs.c4
  functions/uac1.aud                       (config 2 only, see 3.4)
  configs/c.1 … c.4/
      MaxPower=500  bmAttributes=0xc0
      strings/0x409/configuration = <label from 1.4>
      (symlinks to functions)
  UDC = <udc name>                         (written last)
```

Each instance `cN` is mounted with `mount -t functionfs cN /dev/ffs-<app>-cN` (the mount source
name must equal the configfs instance suffix; that is how the kernel pairs them).

Modules: `libcomposite`, `usb_f_fs`, and `usb_f_uac1` if 3.4 is used. Root is required.

ref: `orangecar/carplay/src/usb/gadget.rs` (`create`); `orangecar/carplay/src/usb/ffs.rs` (module doc).

### 3.2 FunctionFS descriptor and strings blobs

Descriptors blob written first to each `ep0` (one `write(2)`), v2 format:

| Offset | Size | Value |
|---|---|---|
| 0 | 4 | magic `3` (`FUNCTIONFS_DESCRIPTORS_MAGIC_V2`) |
| 4 | 4 | total length of the blob |
| 8 | 4 | flags = `HAS_FS_DESC(1) \| HAS_HS_DESC(2) \| ALL_CTRL_RECIP(64) \| CONFIG0_SETUP(128)` = **`0xC3`** |
| 12 | 4 | number of FS descriptors |
| 16 | 4 | number of HS descriptors |
| 20 | … | FS descriptors, then HS descriptors, concatenated |

"Number of descriptors" counts every descriptor (interface, HID class, endpoint) individually.

Strings blob written second (one `write(2)`):

| Offset | Size | Value |
|---|---|---|
| 0 | 4 | magic `2` (`FUNCTIONFS_STRINGS_MAGIC`) |
| 4 | 4 | total length |
| 8 | 4 | `str_count` = 1 |
| 12 | 4 | `lang_count` = 1 |
| 16 | 2 | `0x0409` |
| 18 | … | `Apple USB Multiplexor\0` |

Every instance writes the same strings blob (40 bytes). At least one string is needed for the
instance to become ACTIVE. Interface descriptors reference it as string 1 (only the `FF/FE/02`
interface does; all others use iInterface 0 in orangecar).

Flag semantics, verified in `rpi-linux: drivers/usb/gadget/function/f_fs.c` and
`include/uapi/linux/usb/functionfs.h`:

- **`ALL_CTRL_RECIP` (64)** — without it, FunctionFS only receives requests whose recipient is one
  of its interfaces or endpoints; device-recipient requests (`C0 53`, `40 40`, `40 51`) return
  `-EOPNOTSUPP` (stall). Mandatory.
- **`CONFIG0_SETUP` (128)** — lets the function claim requests while the device is unconfigured.
  Mandatory for head units that send `40 51` before SET_CONFIGURATION.
- Flag `16` is `VIRTUAL_ADDR` (not used). Flag `8` is MS OS descriptors (not used).

Expected blob sizes (orangecar unit tests): c1 80 bytes, c2 legacy 138, c2 HID-only 70, c3 126,
c4 190, strings 40. Implementers should write equivalent golden-size and structure tests.

Per-speed descriptor content (each FunctionFS instance numbers its own interfaces from 0):

| Instance | Descriptors per speed (in order) |
|---|---|
| c1 | IF0 `06/01/01` 3 eps; bulk OUT; bulk IN; interrupt IN |
| c2 (with `f_uac1`) | IF0 `03/00/00` 1 ep; HID class descriptor; interrupt IN |
| c2 (legacy, no `f_uac1`) | IF0 `01/01/00` 0 eps; IF1 alt0 `01/02/00` 0 eps; IF1 alt1 1 ep; iso IN (attr `0x05`, mps 192, interval 1, 7-byte form); IF2 `03/00/00`; HID class descriptor; interrupt IN |
| c3 | c1 content; IF1 `FF/FE/02` 2 eps iInterface 1; bulk OUT; bulk IN |
| c4 | c3 content; IF2 alt0 `FF/FD/01` 0 eps; IF2 alt1 2 eps; bulk IN; bulk OUT |

ref: `orangecar/carplay/src/usb/ffs.rs` (`descriptors`, `strings`, `DESCRIPTOR_FLAGS`, golden tests).

### 3.3 FunctionFS rules that constrain the descriptors (kernel-verified)

1. **Endpoint identity.** The kernel records the address of the n-th endpoint descriptor of the
   first speed parsed; every other speed must list the same addresses in the same order. Endpoint
   file `epN` is the n-th endpoint descriptor. Two descriptors with the same address at one speed
   fail the bind with "two …speed descriptors for EP". Hence: no second alternate setting reusing
   the same endpoint pair (config 4's alt 2 is dropped), and in legacy c2 the iso `0x81` appears once.
2. **Addresses on the wire are not the ones you wrote.** At bind the kernel runs endpoint
   autoconfiguration and overwrites `bEndpointAddress` with the UDC's physical address (unless
   `VIRTUAL_ADDR` is set). So the car will see addresses chosen by the UDC driver, not necessarily
   `0x02/0x81/0x83/0x04/0x85/0x86/0x05`. This did not prevent the Jaguar role switch on dwc3.
   Whether SYNC 4 checks endpoint addresses is UNCONFIRMED. If it matters, the only exact route is a
   kernel function driver (catplay's approach).
   Expected mapping on the Pi (inferred from the dwc2 gadget's endpoint list order `ep1in, ep1out,
   ep2in, ep2out, …` and first-fit autoconfiguration; UNCONFIRMED on hardware): PTP becomes
   OUT `0x01`, IN `0x81`, interrupt IN `0x82`; usbmux OUT `0x02`, IN `0x83`; Apple Ethernet IN `0x84`,
   OUT `0x03`. `VIRTUAL_ADDR` is not a fix: with it the kernel puts the written address back into
   the descriptor the host reads while the physical endpoint keeps the autoconfigured address, so
   the two can disagree. Do not set it.
3. **Interface numbers are rewritten** from `usb_interface_id()` in link order. If another function
   is linked into the configuration first, FunctionFS interfaces are numbered after it.
4. **Rejected descriptor types.** Class-specific descriptors are accepted only as: type `0x21` when
   the current interface class is HID (must be exactly 9 bytes), CCID, or DFU. Audio class-specific
   descriptors (`0x24`, `0x25`) are rejected with `-EINVAL`. That is why config 2's real audio
   function cannot come from FunctionFS.
5. **`wIndex` is rewritten in SETUP events** for interface-recipient requests: userspace sees the
   FunctionFS-local interface index (HID is local interface 0 when `f_uac1` supplies 0 and 1), not
   the on-wire number 2. For device-recipient requests `wIndex` is passed through unchanged. Do not
   match HID requests on `wIndex == 2`.
6. **Endpoint budget.** `configfs_composite_bind` calls `usb_ep_autoconfig_reset` after binding
   each configuration's functions, so the budget is per configuration: config 4 needs 4 IN + 3 OUT non-control endpoints. The Pi's
   dwc2 overlay declares 7 TX FIFOs (`g-tx-fifo-size = <512 512 512 512 512 256 256>`). Expected to
   fit. UNCONFIRMED on hardware; if bind fails with `-ENOTSUPP`, first drop the PTP interrupt
   endpoint in configs 3 and 4 (the car selected config 2 anyway).

ref: `rpi-linux: drivers/usb/gadget/function/f_fs.c` (`__ffs_data_do_entity`, `ffs_do_single_desc`,
`__ffs_func_bind_do_descs`, `__ffs_func_bind_do_nums`, `ffs_func_setup`, `ffs_func_req_match`);
`rpi-linux: arch/arm/boot/dts/overlays/dwc2-overlay.dts`.

### 3.4 Config 2 audio via `f_uac1`

To present real USB Audio Class descriptors in config 2, create `functions/uac1.aud`, **link it
into `configs/c.2` before `ffs.c2`** (so the audio function takes interfaces 0 and 1 and the
FunctionFS HID interface becomes 2), and let the c2 FunctionFS blob contain only the HID interface.
Provide a switch to fall back to the legacy bare-descriptor c2 (no `usb_f_uac1` module, or A/B).

**Direction: the references disagree with the kernel, and the spec follows the kernel.**

- A real iPhone (catplay's tables, 1.4) has a Microphone input terminal (`0x0201`), a USB-streaming
  output terminal (`0x0101`) and one isochronous **IN** endpoint: audio flows phone to car.
- orangecar writes `c_chmask=3`, `c_ssize=2`, `c_srate=<9 rates>`, `p_chmask=0`, with a comment that
  this is "capture (gadget to host, so an IN endpoint)". That comment is wrong for Linux `f_uac1`:
  `EPOUT_EN = (c_chmask != 0)` and `EPIN_EN = (p_chmask != 0)`. `c_*` is what the gadget *captures*
  from the host: it creates a USB-streaming input terminal, a Speaker output terminal (`0x0301`) and
  an isochronous **OUT** endpoint. `p_*` creates the Microphone input terminal, the USB-streaming
  output terminal and the isochronous **IN** endpoint. So orangecar's config 2 on the wire is the
  mirror image of an iPhone's, and that mirrored layout is the one that worked on the Jaguar.
  orangecar itself states the car's dependence on the audio interface "was never isolated".

Attribute sets (knob `uac1_direction`, see 8.4):

| Setting | Attributes | Result |
|---|---|---|
| `iphone` (default) | `p_chmask=3`, `p_ssize=2`, `p_srate=8000,11025,12000,16000,22050,24000,32000,44100,48000`, `c_chmask=0`, `p_mute_present=0`, `p_volume_present=0` | Mic terminal, streaming terminal, iso IN, no feature unit |
| `orangecar` | `c_chmask=3`, `c_ssize=2`, `c_srate=<same list>`, `p_chmask=0` | Speaker terminal, iso OUT; exactly what the Jaguar accepted |

`p_mute_present` / `p_volume_present` (and the `c_` pair) default to 1 in 6.12. When either is set
for an enabled direction, `f_uac1` adds a Feature Unit and an **interrupt IN endpoint on the
AudioControl interface** (`bNumEndpoints = 1`); a real iPhone's AudioControl interface has no
endpoint and no feature unit. Set both to 0 for the enabled direction. (orangecar leaves the
defaults, so its AC interface carries the feature unit and the extra endpoint.)

Even with the `iphone` setting the bytes are not identical to a real device (`f_uac1`'s iso
endpoint is `bmAttributes 0x05` with a kernel-computed `wMaxPacketSize`, the real one is `0x01` /
192; terminal ids and `wTotalLength` differ). UNCONFIRMED which of the two settings SYNC 4 prefers
or whether it looks at all: dump config 2 with `lsusb -v` on the bench for both and keep the dumps.

ref: `orangecar/carplay/src/usb/gadget.rs` (`UAC1_ATTRS`, link order comment);
`orangecar/carplay/src/usb/ffs.rs` (`uac1_enabled` doc); `orangecar/docs/protocol.md` 1.2;
`catplay/.../g_iphone/gadget/interfaces.h`, `interfaces_audio.h`;
`rpi-linux: drivers/usb/gadget/function/f_uac1.c` (`EPIN_EN`, `EPOUT_EN`, `FUIN_EN`, terminal
descriptors, `ac_int_ep_desc`), `u_uac1.h` (defaults).

### 3.5 ep0 handling rules

1. Open each instance's `ep0` read+write, write descriptors, write strings. Do this for all four
   **before** writing the `UDC` attribute.
2. Keep all four `ep0` fds open for the entire device phase. Closing any one unbinds the gadget.
3. One thread, one `poll(2)` over the four fds (`POLLIN`), 200 ms timeout. Do not use one reader
   task per fd: after a SETUP event the next I/O on that fd *is* the data/status stage.
4. Events are 12-byte `struct usb_functionfs_event`: bytes 0..7 the setup packet
   (`bmRequestType, bRequest, wValue, wIndex, wLength`), byte 8 the type:
   `BIND=0, UNBIND=1, ENABLE=2, DISABLE=3, SETUP=4, SUSPEND=5, RESUME=6`. A short read is ignored.
5. Answering a SETUP:
   - IN request with data: exactly one `write(2)` of `min(len, wLength)` bytes. A zero-length write
     is a real ZLP and must be a real syscall (buffered writers skip empty writes).
   - OUT request: exactly one `read(2)` of `wLength` bytes (0 for no data stage; that read performs
     the status stage). Never loop to fill: a second read would return the next *event*.
   - Stall: perform I/O in the wrong direction (a `read` on an IN request, a `write` on an OUT
     request). The kernel halts ep0 and returns `EL2HLT`; treat that errno as success.
6. Requests arrive on the ep0 of the **active** configuration's instance; in configuration 0 they
   arrive on the first instance that matches (c1). Handle identically on all four.
7. `EIDRM` / `ESHUTDOWN` / `EINTR` on an ep0 read mean a host reset mid-transfer: log, sleep 50 ms,
   continue. `POLLNVAL` is fatal.
8. Every 200 ms also read `/sys/class/udc/<udc>/state` and `current_speed`; log changes; record the
   instant the state becomes `configured` (input to 2.4). Warn loudly if speed is not `high-speed`.
9. On `40 51 wValue=1`: perform the status stage (zero-length read) **first**, then leave the loop.
   Proceed to phase B even if that read failed; the car did ask.

ref: `orangecar/carplay/src/usb/ffs.rs` (`Ep0Set`, `ep0_write`, `ep0_read`, `answer_setup`,
`capture_blocking`, `handle_event`); `rpi-linux: f_fs.c` (`__ffs_ep0_stall`).

### 3.6 Teardown (idempotent, tolerant of partial state)

Order: close all ep0 fds; write empty string to `UDC`; remove function symlinks from every config;
`rmdir` each `configs/c.N/strings/0x409` then `configs/c.N`; unmount every FunctionFS mount of ours
(plain `umount`, then `umount -l` if busy); `rmdir` mount points; `rmdir` each `functions/*`;
`rmdir` custom string groups, `strings/0x409`, then the gadget directory. Collect errors and report
them together; a missing path is not an error. Run the same teardown at startup to clear leftovers
of a crashed run, and on SIGTERM.

ref: `orangecar/carplay/src/usb/gadget.rs` (`remove`, `umount_ffs`).

---

## 4. Phase B: the role switch

### 4.1 Reference sequence (orangecar, RK3588/dwc3)

1. Snapshot `/sys/class/net/*` names (to recognise the new netif later).
2. ep0 fds are already closed. Remove the gadget completely (3.6).
3. Record which root hubs are bound.
4. Sleep the role-switch delay: default **10 ms**, configurable 0–2000 ms.
5. Add a usbcore quirk entry for the car (4.4).
6. Detach whatever else drives the port role (on RK3588: unbind the `typec_fusb302` driver, because
   the car's ~220 ms VBUS cycle made tcpm push the role back to device ~5 s in).
7. Write `host` to the role knob. Tried in order: `/sys/class/usb_role/*/role`; dwc3 debugfs `mode`;
   platform `role`; Rockchip `otg_mode`. Record every knob that accepted the write.
8. Wait 300 ms, read back, log one summary line.
9. Poll for the car's device every 25 ms for up to 20 s (section 5).
10. On any failure after step 7: write `device` back to exactly the knobs that accepted `host`,
    re-attach what step 6 detached. Without this the next attempt fails at "bind to UDC".

catplay does the same in-kernel: on `0x51` it queues the ZLP, sets status `roleswitch`, then on a
worker: unregisters the composite driver, writes `host` to
`/sys/class/usb_role/<name>-role-switch/role`, waits up to 5000 ms for a USB device that has
`FF/F0/00` + `02/0D` + `0A/00` interfaces, makes sure its iAP2 driver and `cdc_ncm` are bound
(5000 ms), publishes status `accessory`, then polls every 100 ms; when the accessory disappears it
writes `device` and re-registers the gadget. On probe failure: status `roleswitchfailed`, rebind the
gadget after a 2000 ms debounce.

ref: `orangecar/carplay/src/host/mod.rs` (`run`, `RoleRollback`); `orangecar/carplay/src/host/role_switch.rs`
(`switch_to_host`, `revert_to_device`); `orangecar/docs/protocol.md` 2.1;
`catplay/.../g_iphone/gadget/iphone_dev.c`, `iphone_rs.c`, `scan/iap2_scan.c`.

### 4.2 Raspberry Pi 5 mapping (not covered by any reference; verified against kernel source only)

| Item | Pi 5 fact | Source / status |
|---|---|---|
| Controller behind the USB-C connector | BCM2712 Synopsys **dwc2** at `usb@480000` (`compatible = "brcm,bcm2835-usb"`, reg `0x10_00480000`), `status = "disabled"` by default | `rpi-linux: arch/arm64/boot/dts/broadcom/bcm2712-ds.dtsi` |
| Enabling it | `dtoverlay=dwc2,dr_mode=otg` in `/boot/firmware/config.txt` (must apply to the Pi 5, e.g. under `[all]`) | `rpi-linux: overlays/README`, `dwc2-overlay.dts`. Raspberry Pi's OTG white paper confirms the SoC's OTG function is exposed on the Pi 5 power connector and that there is no OTG_ID line. |
| UDC name | expected `1000480000.usb` | UNCONFIRMED. Discover at runtime from `/sys/class/udc` (sorted, first; warn if more than one). |
| Runtime role knob | dwc2 registers a `usb_role_switch` **only if the node has the `usb-role-switch` property**, and then sets `allow_userspace_control = true` | `rpi-linux: drivers/usb/dwc2/drd.c` (`dwc2_drd_init`). The stock overlay does **not** add the property. |
| Path of the knob | `/sys/class/usb_role/<dwc2 dev name>-role-switch/role`, accepts `host`, `device`, `none` | name pattern as used by catplay (`iphone_rs.c`); UNCONFIRMED for the Pi. |
| What a write does | `host`: override A-session + VBUS valid, force host mode. `device`: override B-session + VBUS valid, force device mode, clear soft-disconnect. `none`: fall back to the default mode | `drd.c` (`dwc2_drd_role_sw_set`) |
| dwc2 debugfs | has `state`, `fifo`, `params`, `hw_params`, read-only `dr_mode`. **No writable `mode` file.** The dwc3 debugfs trick does not exist here. | `rpi-linux: drivers/usb/dwc2/debugfs.c` |
| Type-C controller in Linux | none (no tcpm/fusb302 on this port), so step 6 of 4.1 has no equivalent | UNCONFIRMED |
| VBUS | The Pi cannot source VBUS on this connector; the car keeps sourcing it in both phases. The role-switch path overrides VBUS-valid in the controller, so host mode does not depend on VBUS sensing. | derived from `drd.c`; UNCONFIRMED on hardware |
| Bootloader | Early Pi 5 bootloaders lacked initialisation needed for the dwc2 port; update the EEPROM first | raspberrypi/bookworm-feedback issue 77 (2023) |

**Required custom device-tree overlay** (to be written by the implementers; a few lines): target
the same `&usb` node as the stock dwc2 overlay and add

- `dr_mode = "otg";`
- `usb-role-switch;`
- `role-switch-default-mode = "peripheral";` (so that with role `none` the controller comes up as a
  device with B-session valid; without a default the driver enables the overrides with neither
  session valid and the gadget will not connect until `device` is written)
- the FIFO sizes of the stock overlay, `status = "okay"`.

Load it instead of (or after) `dtoverlay=dwc2`. Regardless of the default, the program must write
`device` to the role knob before binding the gadget, and verify by reading it back.

**Pi 5 role-switch sequence:**

1. ACK `40 51`, leave the ep0 loop, close the four ep0 fds.
2. Write empty string to the gadget's `UDC`.
3. Sleep the configured delay (default 10 ms) measured from the ACK.
4. Write `host` to the role knob. Read back. **The read-back proves nothing**: while the car feeds
   VBUS, dwc2 takes the A-session for valid already and does not force host mode (measured on a Pi 5,
   kernel 6.18.65; `drd.c`, `dwc2_ovr_avalid`). Check `GINTSTS` bit 0 and set `GUSBCFG` force-host
   when needed (`carlink-usb/src/dwc2.rs`). Host mode follows after about 100 ms, port power after
   about 160 ms.
5. Finish gadget teardown (3.6) — may be done after step 4 to shorten the gap. orangecar's
   hardware-proven order is full teardown **before** the switch; start with that order and only
   reorder if the measured ACK-to-host latency exceeds ~100 ms. UNCONFIRMED which bound SYNC 4 needs.
6. Wait for a new root hub / the car's device (section 5).
7. On failure: write `device`, rebuild the gadget, wait >= 2 s (catplay's debounce) before
   re-presenting. Between whole attempts keep >= 20 s spacing: orangecar found that retrying every
   5 s "wore out" the Jaguar's CarPlay daemon.

**Fallback if the `usb-role-switch` property does not work on the Pi 5:** apply/remove device-tree
overlays at runtime (`dtoverlay -r` then `dtoverlay dwc2 dr_mode=host`), which re-probes the
driver. Slow (hundreds of ms or more) and UNCONFIRMED. A last resort is a small out-of-tree kernel
module in the style of catplay's `g_iphone`.

### 4.3 Host-side kernel driver caveats on the Pi

- With `dtoverlay=dwc2` the upstream `dwc2` driver also provides the host controller (not the
  legacy `dwc_otg` FIQ driver). High-speed bulk plus one interrupt endpoint is within its abilities.
  UNCONFIRMED under sustained video load.
- **USB2 LPM.** On the Jaguar, sessions died ~4.3 s after authentication until USB2 hardware LPM
  was disabled for the car's device (usbcore quirk flag `k`). That was with an xHCI host (dwc3).
  The dwc2 host driver is not believed to enable USB2 hardware LPM for attached devices, so the
  problem may not exist on the Pi. UNCONFIRMED: apply the quirk anyway (4.4).
- Set `power/control=on` on the car's device node as soon as it appears (no autosuspend).
- Never suppress `/sys/bus/usb/drivers_autoprobe`. It is global: before the switch it stops the hub
  driver binding the new root hub; after it, the generic `usb` driver never selects a configuration.
  orangecar lost two car trips to this. On startup force it back to `1` in case a crashed run left
  it at `0`.

ref: `orangecar/carplay/src/host/mod.rs` (`defer_ncm_bind` doc, `pin_device_awake`);
`orangecar/docs/protocol.md` 2.3, 2.5, 7.1.

### 4.4 usbcore quirks for the car's device

Jaguar's device (`8086:9999`, "Wind River Systems" / "Gadget MFi v0.1") needed
`/sys/module/usbcore/parameters/quirks` to contain `8086:9999:ak`:

- `a` = `USB_QUIRK_STRING_FETCH_255`: its string descriptor 3 is exactly 64 bytes and it sends no
  terminating zero-length packet, so the kernel's 255-byte string fetch hangs 4 s, fails with `-71`
  and wedges the device.
- `k` = `USB_QUIRK_NO_LPM`: see 4.3.

The quirk must be present **before** the device enumerates, but the Ford's VID:PID is unknown until
it has enumerated once. Specification:

1. Keep a persisted "known car devices" list (VID:PID). Seed it with `8086:9999`.
2. Before every role switch, merge `VID:PID:ak` for every known entry into the quirks parameter
   (comma-separated list; upgrade an existing entry for the same VID:PID by adding missing flags;
   leave other entries alone).
3. When a car device is identified (section 5) whose VID:PID is not in the list, add it, persist,
   and log that the *next* attempt will carry the quirk.
4. **Never run `lsusb -v` against the car, and never read its string descriptors from userspace**
   (libusb/nusb string reads do the same 255-byte fetch and are not covered by the kernel quirk).
   Identify the car by interface class codes only.

ref: `orangecar/carplay/src/host/role_switch.rs` (`apply_car_usb_quirk`, `quirks_with_car_entry`);
`orangecar/docs/protocol.md` 1.6, 2.3.

---

## 5. Phase C entry: finding and claiming the car's device

### 5.1 What the car looks like (Jaguar; other cars per catplay's matcher)

One configuration, self-powered, high speed, `bcdUSB 0x0210`:

| IF | Class | Endpoints | Role |
|---|---|---|---|
| 0 | `FF/F0/00` | bulk IN `0x81`, bulk OUT `0x02`, mps 512, on alt 0 | **iAP2** |
| 1 (IAD 1–2) | `02/0D/00` | interrupt IN `0x85`, mps 16 | CDC-NCM control: Header, Union 1→2, Ethernet functional descriptor (`iMACAddress = 3`), NCM 1.0 |
| 2 | `0A/00/01` | alt 0 none; alt 1 bulk IN `0x83`, bulk OUT `0x04` | CDC-NCM data |

catplay's own car-side gadget (used for tests) declares the iAP2 interface as vendor `FF/F0/00`
named `iAP Interface` with two bulk endpoints and a Microsoft OS "iAP2" compat id, plus kernel NCM
with fixed MACs. catplay's host driver also notes "some accessories add an interrupt IN endpoint to
the iAP2 interface; it is kept polled, the payload is unused". Some iAP2 interfaces put the bulk
pair on alt 1 with an empty alt 0.

SYNC 4's VID:PID, strings, interface order and alt-setting layout are **UNCONFIRMED**. Log the full
configuration descriptor (from sysfs `descriptors`, not via string requests) on first contact.

ref: `orangecar/docs/protocol.md` 2.2; `orangecar/carplay/src/host/usb_host.rs`;
`catplay/.../g_iphone/scan/iap2_scan.c` (`match_accessory_usb_device`);
`catplay/.../g_iphone/iap2_usb_bulk/iap2_usb_bulk.c` (id table, interrupt endpoint note);
`catplay/usb/catplay_iap2_usb_gadget/src/gadget/gadget.rs`.

### 5.2 Discovery algorithm

1. Poll every **25 ms**, timeout **20 s** (the car allows ~4 s from its enumeration to our iAP2
   SYN|ACK, so detection latency is taken straight out of that budget). A udev/netlink hotplug
   subscription is an acceptable replacement for polling.
2. Consider **only devices whose sysfs path lies under the role-switched controller's platform
   device** (path component equal to the dwc2 device name). orangecar once claimed a 4G modem on
   another controller as "the car" 2 ms after the switch. On the Pi 5 this also excludes everything
   on the RP1 xHCI ports.
3. Candidate = has an interface of class `0xFF` with a bulk IN + bulk OUT pair on some alt setting.
   Prefer subclass `0xF0`, protocol `0x00`. Record interface number, alt setting, both addresses,
   and an optional interrupt IN endpoint.
4. NCM = interface `02/0D` (control) and `0A/00` (data). NCM may be absent at this point; do not
   fail discovery for that.
5. Do not key on VID:PID.
6. Set `power/control=on`. Claim the iAP2 interface from userspace (detach any kernel driver
   first), select the recorded alt setting if non-zero, open both bulk endpoints. Use 16 KiB
   transfer buffers.
7. If an interrupt IN endpoint exists on the iAP2 interface, keep it polled and discard the data.
8. Hand the bulk pair to the iAP2 layer immediately (see spec for iAP2).

Error recovery on the bulk pipe: on `-71` (EPROTO) or a stall, cancel pending transfers,
`CLEAR_FEATURE(ENDPOINT_HALT)` on OUT then IN, rebuild the transfer queues, resend. If the device
vanished and reappeared (the Jaguar sometimes detaches and re-presents 0.3–0.5 s after
authentication), repeat only steps 1–8 with a 1.5 s timeout, without touching the role; allow up to
3 such cycles and 2 iAP2 bring-up retries.

ref: `orangecar/carplay/src/host/usb_host.rs` (`scan_once`, `on_role_switched_controller`,
`UsbHostTransport::open`, `recover`); `orangecar/carplay/src/host/mod.rs` (`reacquire_car`);
`orangecar/docs/protocol.md` 2.2, 2.4.

### 5.3 The CDC-NCM function is the car's; the Pi runs the host driver

- Driver: kernel `cdc_ncm` (host side). The netif MAC on the Pi comes from the car's Ethernet
  functional descriptor string (`iMACAddress`).
- Stock `cdc_ncm` failed on the Jaguar in three ways; orangecar ships an out-of-tree patched build
  (diff against 6.18.20 `drivers/net/usb/cdc_ncm.c`):
  1. `iMACAddress` pointed at a non-hex string, bind failed with "failed to get mac address" and no
     netif appeared. Patch: on failure call `eth_hw_addr_random()` and continue.
  2. `usb_set_interface(data, alt 1)` 10–20 ms after SET_CONFIGURATION made the gadget fault
     (`-71`, then "can't set config #1"). Patch: `msleep(220)` before it (the commercial dongle's value).
  3. NTB sizes: cap initial RX at 12288 and TX at 15224 bytes (the commercial dongle's values).
  4. Plus an optional `hold_apple_gadget` bool module parameter that makes `cdc_ncm_bind` return
     `-ENODEV` before touching the device (default off; did not help in car tests).
  `MODULE_VERSION("rascar-3")` lets userspace check `/sys/module/cdc_ncm/version`.
- Whether SYNC 4 needs any of these is **UNCONFIRMED**. Plan: try the stock Raspberry Pi OS module
  first; build the patched module (same three changes, against the running `6.12.y` source, as a
  DKMS-style out-of-tree build that must be rebuilt on every kernel update) only if the kernel log
  shows one of the three signatures above.
- Ordering constraint: `cdc_ncm`'s alt-setting switch landing during the iAP2 handshake stalled the
  car's iAP2 bulk OUT for 0.4–1.4 s. After claiming iAP2, **wait until a `net/` child appears under
  one of the car's USB interface directories** (poll 10 ms, timeout 1500 ms; `cdc_ncm` registers the
  netdev last, after the alt switch), then start iAP2. If it never appears, start iAP2 anyway.
- Keep the system's network managers off this link: a systemd `.link` matching `Driver=cdc_ncm`
  with `NamePolicy=kernel` and `MACAddressPolicy=none`, and mark the interface unmanaged (on
  Raspberry Pi OS Trixie that means NetworkManager: `unmanaged-devices=driver:cdc_ncm`; orangecar's
  example is for systemd-networkd). Reason: udev renamed `usb0` up to 4.8 s after it appeared,
  while already configured.
- Addressing, sysctls, mDNS: see the networking spec. For cross-reference only: orangecar uses the
  kernel's EUI-64 link-local (`addr_gen_mode=0`), DAD off, plus static `192.168.0.2/24`; catplay
  assigns a fixed `fe80::1234:5678:9abc:def0/64` with `addr_gen_mode=1`.

ref: `orangecar/kernel/README.md`, `orangecar/kernel/cdc_ncm/cdc_ncm-rascar.patch`;
`orangecar/carplay/src/host/mod.rs` (`wait_for_ncm_bind`); `orangecar/setup/carplay-debug/01-rascar-carplay-ncm.link`,
`.network`; `orangecar/docs/protocol.md` 4.1–4.5; `catplay/usb/catplay_iap2_usb/src/ncm_helper.rs`.

---

## 6. State machine

```
            +-----------+
   start -> |  CLEANUP  |  remove stale gadget, autoprobe=1, role knob := device, quirks merged
            +-----+-----+
                  v
            +-----------+
            |  BUILD    |  configfs tree, mount 4x FunctionFS, write blobs to 4x ep0
            +-----+-----+
                  v
            +-----------+   UDC state != configured for long: keep waiting (cable/car off)
            | PRESENTED |   bind UDC; poll 4x ep0 + UDC state every 200 ms
            +-----+-----+
     configured   |            no 40 51 after grace (45 s, x2 up to 60 s)
                  v           +------------------------------+
            +-----------+     |  soft_connect off 1 s / on   |
            | CONFIGURED| ----+                              |
            +-----+-----+ <----------------------------------+
        40 51 wValue=1 (ACK first)
                  v
            +-----------+   failure: role := device, wait >= 2 s, -> BUILD
            | SWITCHING |   close ep0s, unbind UDC, delay 10 ms, role := host, teardown
            +-----+-----+
     root hub + car device seen (<= 20 s, 25 ms poll)
                  v
            +-----------+   device gone and back within 1.5 s: re-claim (<= 3 times)
            |   HOST    |   claim iAP2, wait cdc_ncm netdev (<= 1.5 s), hand off to iAP2 / network
            +-----+-----+
     car device gone for good, or session error
                  v
            +-----------+
            |  REVERT   |  role := device; wait >= 20 s between whole attempts; -> BUILD
            +-----------+
```

Other inputs:

- `40 51 wValue=0`: stay in CONFIGURED, log. Do not re-present (it cut live sessions on the Jaguar).
- FunctionFS `UNBIND` event while PRESENTED/CONFIGURED: cable pulled or host reset; stay, keep polling.
- FunctionFS `SUSPEND`: log only in the device phase. (catplay's *car-side* code treats SUSPEND as
  the only cable-pull hint, with the remark that the iPhone never provides VBUS; not applicable to us.)
- SIGTERM in any state: full teardown, role := device, `drivers_autoprobe` := 1.

Exported status (for the UI and other subsystems), mirroring catplay's sysfs strings:
`initial, bind, enabled, disabled, suspended, roleswitch, roleswitchfailed, accessory, unbind`.

ref: `orangecar/carplay/src/main.rs` (phases 1a–1d, 3); `orangecar/setup/carplay-debug/rascar-carplay.service`
(`RestartSec=20` rationale); `catplay/.../g_iphone/gadget/g_iphone_impl.c` (`g_iphone_status_str`);
`catplay/usb/catplay_iap2_usb_host/src/carplay_phone_gadget.rs` (timeouts 5000 ms accessory detect,
8000 ms iAP2 negotiate, 1000 ms restart delay).

---

## 7. Bring-up order from power-on (Pi 5)

Boot-time (once, by the installer):

1. Update the bootloader EEPROM.
2. `/boot/firmware/config.txt`: load the custom dwc2 overlay of 4.2 for the Pi 5.
3. `/etc/modules-load.d`: `libcomposite` (`CONFIG_USB_CONFIGFS=m` in `bcm2712_defconfig`; `dwc2` is built in, `CONFIG_USB_DWC2=y`, and `cdc_ncm` is a module).
4. Install the `.link` file and the NetworkManager unmanaged rule for `cdc_ncm` (5.3).
5. Make sure debugfs is not required (it is not, on dwc2).
6. systemd unit: root, `Restart=always`, `RestartSec=20`, `TimeoutStopSec=15`, no start limit.

Every start of the service:

1. `drivers_autoprobe` := 1. `modprobe cdc_ncm` (so its bind cost is not paid at car enumeration).
2. Merge car quirks (4.4).
3. Role knob := `device`; verify.
4. Gadget cleanup, then build (3.1), open ep0s and write blobs (3.2), then bind the UDC.
5. ep0 loop (3.5) until role switch.
6. Role switch (4.2), discovery and claim (5.2), NCM settle (5.3), hand-off.

Time budget: orangecar's service started ~9.5 s after power-on and the gadget was bound ~2 s later;
the Jaguar needed 22–27 s from its own power-on before sending `40 51`, so the Pi's boot time was
not the limiting factor there. The Pi should still present within ~15 s of power-on.
UNCONFIRMED for SYNC 4 (whose USB port may also be powered before/after ignition differently).

---

## 8. Rust implementation guidance

### 8.1 The `usb-gadget` crate (docs.rs, version 1.3.0 at time of writing; catplay pins 0.7.5)

What it offers:

- `Gadget` (fields: `name`, `device_class`, `id`, `strings: HashMap<Language, Strings>`,
  `max_packet_size0`, `device_release` (BCD, each digit <= 9), `usb_version`, `max_speed`,
  `os_descriptor`, `web_usb`, `configs: Vec<Config>`, `keep_on_error`), `Gadget::new`,
  `with_config`/`add_config`, `register()`, `bind(&Udc)`; `RegGadget` unbinds and removes on drop.
- `Config` (`max_power` in mA, `self_powered`, `remote_wakeup`, `description`, `functions`).
  Multiple configs are representable (`Vec<Config>`).
- `Udc`, `default_udc()`, `udcs()`, `Udc::set_soft_connect`, `remove_all()`, `unbind_all()`.
- `function::custom` (FunctionFS): `Custom::builder()`, `Interface::new(class, name)`,
  `with_endpoint(Endpoint::bulk(dir))`, `CustomDesc` (extra class descriptors),
  builder fields `all_ctrl_recipient`, `config0_setup`, `ffs_dir`, `ffs_no_disconnect`,
  `ffs_no_init`, `ffs_no_mount`, method `existing(ffs_dir)` (use a FunctionFS mounted by someone
  else), `ffs_descriptors_and_strings()` (returns the two blobs). Events: `Bind, Unbind, Enable,
  Disable, Suspend, Resume, SetupHostToDevice(CtrlReceiver), SetupDeviceToHost(CtrlSender), Unknown(u8)`.
  Async with the `tokio` feature (`wait_event`).
- `function::net` with `NetClass::Ncm` (`dev_addr`, `host_addr`, `qmult`), `function::audio`
  (UAC1/UAC2), `function::hid`, others.

What it does **not** obviously give us (each UNCONFIRMED against the crate source):

- byte-exact control of the FunctionFS descriptor blob (interval values, the bare alt-setting
  layouts of 1.4, iInterface = 0 on most interfaces);
- extra custom gadget string groups (the pad string);
- guaranteed "exactly one syscall per ep0 stage" and explicit stall on the wrong direction
  (likely available as `halt()` on the control objects);
- linking a kernel function and a FunctionFS function into one config in a chosen order (probably
  yes: order of `with_function`).

**Recommendation:** implement configfs + FunctionFS directly (std::fs, `nix`/`rustix` for
`mount`, `poll`, raw `read`/`write`). It is ~500 lines, has no async requirements, and makes the
blobs unit-testable on any OS as pure functions. Optionally use `usb-gadget` only for `Udc`
discovery/`set_soft_connect`. Note that **`f_ncm` / `NetClass::Ncm` is not needed on the Pi at all**
(section 0); it is only useful for building a *car simulator* on a second board.

Do not use catplay's kernel-module route as the starting point: it needs an out-of-tree module
rebuilt for every Raspberry Pi kernel update, and catplay ships no licence file (its `g_iphone`
sources carry `SPDX GPL-2.0` headers). Its descriptor tables are still the best statement of what a
real iPhone exposes.

### 8.2 Host side

- `nusb` (pure Rust, async) for enumeration and the iAP2 bulk pair; it reads sysfs and does not
  issue string requests during listing. Do not call manufacturer/product/serial string getters on
  the car's device unless they are served from sysfs cache; simplest rule: never.
- Role knob, quirks, autoprobe, `power/control`: plain sysfs writes followed by a read-back check.
  A sysfs write that "succeeds" is not proof; the proof is the car's device appearing.

### 8.3 Module boundary (suggested)

```
usb::identity      serial persistence, constants of section 1
usb::descriptors   pure fns -> FunctionFS blobs, HID report descriptor (unit tests, no I/O)
usb::gadget        configfs create/bind/unbind/remove, FunctionFS mount, soft_connect
usb::ep0           poll loop, classify(setup) -> Answer, answer(), outcome = RoleSwitch
usb::role          role knob discovery, set/verify/revert guard, quirks, autoprobe guard
usb::car           discover + claim (5.2), recover(), reacquire()
usb::ncm_gate      wait for cdc_ncm netdev (5.3)
```

`classify` must be a pure function over `(bmRequestType, bRequest, wValue, wIndex, wLength)` with a
table test reproducing 2.1.

### 8.4 Configuration knobs (names free; defaults fixed here)

| Knob | Default | Range |
|---|---|---|
| USB serial pin | unset | 40 hex chars |
| serial store path | `/var/lib/<app>/usb_serial` | |
| rotate serial after failed attempt | off | |
| bcdDevice | `0x1001` | |
| config-2 audio via `f_uac1` | on | on/off |
| `uac1_direction` (3.4) | `iphone` (`p_*`, iso IN) | `iphone` / `orangecar` (`c_*`, iso OUT) |
| hide CarPlay (`C0 53` -> zeros) | off | diagnostic |
| role-switch grace before re-presenting | 45 000 ms | >= 500 ms |
| re-present off time | 1000 ms | |
| ACK-to-host delay | 10 ms | 0–2000 ms |
| car enumeration timeout / poll | 20 s / 25 ms | |
| NCM bind settle timeout / poll | 1500 ms / 10 ms | |
| UDC name, role-switch path | auto-discover | explicit override |
| attempt spacing | 20 s | |

### 8.5 Logging requirements

One line per ep0 event with a monotonic millisecond stamp and the decoded setup packet; one line
per answer; UDC state/speed changes; a single grep-able line for the role-switch result
(method, read-back, value after 300 ms); the car's VID:PID and interface table on first contact.
These lines are the only evidence available after a failed attempt in the car.

---

## 9. Power over the same cable (project requirement: the car powers the Pi and carries CarPlay)

Facts:

1. In wired CarPlay the car supplies VBUS in **both** phases; the phone-side device never sources
   VBUS (catplay comment in `accessory_gadget.rs`; orangecar `hardware.md` "Do not back-feed VBUS").
   So a Pi 5 that is electrically only a sink on its USB-C connector is compatible in principle.
2. The gadget declares `bMaxPower` 500 mA. The Jaguar additionally announced 2100 mA to its
   "phone" over iAP2. What a 2022 Bronco's data port actually delivers is UNCONFIRMED.
3. Raspberry Pi 5: recommended supply 5 V / 5 A; it runs from 3 A supplies and then limits its own
   downstream USB ports to 600 mA total. Without a 5 A PD source there is a boot-time warning, and
   USB/NVMe boot is disabled unless `usb_max_current_enable=1` (or `PSU_MAX_CURRENT`) is set. Boot
   from SD card to avoid that dependency.
4. The Pi 5 has no hardware H.264 encoder; software encoding raises CPU power draw. A car data
   port in the 1.5–2.4 A range is marginal for a loaded Pi 5.
5. orangecar's author, on a different board with NVMe, recorded brown-outs on the car's USB-C port
   and explicitly recommends **not** powering the board from the CarPlay port.
6. **The Jaguar cycled VBUS for ~220 ms during its own role flip.** If SYNC 4 does the same, a Pi
   powered only from that VBUS will reset at the exact moment of the role switch, boot, present
   again, be role-switched again, and loop forever.

Requirements derived for this subsystem:

- R1. Before any CarPlay work, run a **probe build** that only does phase A, ACKs `40 51`, and then
  logs (to persistent storage, fsync per line) whether the Pi stays powered across the next 2 s,
  sampling `vcgencmd get_throttled` and the PMIC's external 5 V reading every 10 ms. This settles
  item 6 for the Bronco.
- R2. If VBUS dips: the single-cable goal needs hold-up energy between the connector and the Pi
  (a 5 V UPS/supercapacitor stage that bridges >= 300 ms at the Pi's load), or the 5 V must come
  from a separate fused 12 V to 5 V converter with the cable's VBUS wire not connected to the Pi
  (data, ground and CC only). Tying a second 5 V source to the same rail as the car's VBUS is not
  acceptable.
- R3. Software must treat every start as a possible post-brown-out restart: persist nothing
  mid-switch that can be half-written; all state files use temp + fsync + rename.
- R4. Keep CPU load low during phase A/B (do not start the encoder or the UI's heavy work until
  the host phase is established) to reduce the chance of an undervoltage reset at the critical moment.
- R5. Do not enable `usb_max_current_enable=1` on car power.

ref: `orangecar/docs/hardware.md` (Power, The car link); `orangecar/docs/protocol.md` 2.1 ("Why
fusb302 must be unbound"), 7.8; `orangecar/carplay/src/host/mod.rs` (`log_typec_vbus_state`);
Raspberry Pi "USB Power Delivery on Raspberry Pi 5" and "Using OTG mode on Raspberry Pi SBCs"
white papers.

---

## 10. Bench testing without the car

- **Descriptor check:** plug the Pi into a Linux PC, `lsusb -v -d 05ac:12a8` (safe against our own
  gadget), compare all four configurations with section 1.4, confirm high speed.
- **Control-request check:** from the PC send `C0 53` (expect `01 00 00 00`), `40 40`, then
  `40 51 wValue=1` (expect the Pi to vanish from the bus within ~50 ms).
- **Role-switch check:** a second gadget-capable board acting as the car: it starts as host, sends
  the three requests, then switches itself to device and exposes `FF/F0/00` bulk + kernel NCM
  (this is the one place the `usb-gadget` crate's `Custom` + `NetClass::Ncm` fit exactly; see
  `catplay/usb/catplay_iap2_usb_gadget/src/gadget/gadget.rs` for the shape). A plain PC cannot play
  this part because it cannot become a device.
- orangecar keeps Python simulators of the head unit for the same purpose
  (`orangecar/tools/simulate_headunit.py`, `orangecar/tools/bench/`); write new ones rather than
  porting them.

Acceptance for this subsystem: (1) blobs and `classify` pass table tests off-device; (2) PC
enumerates four configs at high speed; (3) `40 51` leads to host mode with the role knob reading
`host` and a root hub present within 100 ms + delay; (4) a simulated car is discovered and its iAP2
bulk pair echoes bytes; (5) kill -9 at any point followed by a restart returns to PRESENTED.

---

## 11. Open items (all UNCONFIRMED)

| # | Item | How to resolve |
|---|---|---|
| 1 | Does the Bronco's SYNC 4 use the classic role-switch path at all, and does it accept this identity? | Phase-A probe build in the car; log every ep0 request. |
| 2 | Does SYNC 4 cycle VBUS at the role flip (section 9, item 6)? | R1 probe. Decides whether single-cable power is possible without hold-up hardware. |
| 3 | Does dwc2's `usb-role-switch` work on the Pi 5's USB-C port with car-supplied VBUS, and what is the device/role-switch name? | Bench test with the custom overlay. |
| 4 | Endpoint addresses on the wire differ from a real iPhone under FunctionFS (3.3 rule 2). Does SYNC 4 care? | Compare `lsusb -v`; if `40 51` never comes, consider a kernel function driver. |
| 5 | `f_uac1` direction in config 2 (3.4): the kernel facts are settled (`c_*` = OUT, `p_*` = IN); open is which layout SYNC 4 accepts (iPhone-like IN vs orangecar's proven-on-Jaguar OUT). | `lsusb -v` both on the bench; A/B in the car only if #1 fails. |
| 6 | dwc2 endpoint budget for config 4 (3.3 rule 6). | Bind on the Pi; read dwc2 debugfs `fifo`. |
| 7 | Which configuration SYNC 4 selects, and whether it sends requests in configuration 0. | Probe log. |
| 8 | SYNC 4's device after the switch: VID:PID, alt settings, extra interrupt endpoint, string/ZLP bug, LPM. | First host-phase contact; then persist the quirk entry. |
| 9 | Whether stock `cdc_ncm` works with SYNC 4 or the three patches are needed. | Kernel log signatures in 5.3. |
| 10 | Cold-start timing of `40 51` on SYNC 4 (grace period tuning) and whether it latches a failed serial. | Probe log over several cold starts. |
| 11 | Serial format (40 hex vs 24 + padding vs 17 chars), `bcdDevice` (`0x1001` vs `0x1602`), `bcdUSB`, string index placement, the `-R` string. | Only if #1 fails; A/B one at a time. |
| 12 | Meaning of `40 40` wValue/wIndex (2.2). | Log only. |
| 13 | Correct reply to `C0 45`, and whether any car sends `C0 52`. | Log only. |
| 14 | ACK-to-host latency bound; whether teardown may be deferred until after the role write. | Measure; sweep 10/50/100/250 ms. |
| 15 | dwc2 host-mode throughput and LPM behaviour on the Pi 5. | Bench with the simulated car. |
| 16 | `bcdUSB` / BOS on the wire from the Pi's dwc2 (`0x0200` or `0x0201`, never orangecar's `0x0210`; section 1.1) and whether SYNC 4 cares. | `lsusb -v` on the bench; probe log in the car. |
| 17 | String indices of configuration names 2-4 differ from a real iPhone under configfs (1.3). | Only if #1 fails; needs a kernel function driver to change. |

---

## Verification notes

Independent pass over this document against `orangecar` (`carplay/src/usb/{gadget,ffs,hid_iap2}.rs`,
`carplay/src/host/{mod,role_switch,usb_host,ncm}.rs`, `kernel/`, `setup/carplay-debug/`,
`docs/{protocol,hardware,tested-vehicles}.md`), `catplay` (`usb/catplay_iap2_usb_host/g_iphone/**`,
`usb/catplay_iap2_usb/src/host/gadget_client.rs`, `usb/catplay_iap2_usb_gadget/src/**`,
`usb/catplay_iap2_usb_host/src/*.rs`), `DiPlay` (`IphoneUsbHost.kt`), the Raspberry Pi kernel
`rpi-6.12.y` (`f_fs.c`, `configfs.c`, `composite.c`, `f_uac1.c`, `u_uac1.h`, `dwc2/{drd,debugfs,Kconfig}`,
`dwc2-overlay.dts`, `bcm2712-ds.dtsi`, `bcm2712_defconfig`) and the `usb-gadget` crate source.
Nothing was executed from the references and nothing was run on hardware.

### Corrected in this pass

1. **String-descriptor indices (1.3).** The text said configuration names follow the device strings
   as a block. In the kernel each configuration's name is followed by its functions' strings before
   the next configuration is handled, so only config 1's name lands on index 5. Table added.
2. **`bcdUSB` (1.1).** "Either is acceptable" was misleading: libcomposite overrides the configfs
   value. On the Pi 5's high-speed-only dwc2 the wire value is `0x0200` or `0x0201`, never the
   `0x0210` + BOS that orangecar's dwc3 showed the Jaguar. New open item 16.
3. **`f_uac1` direction (3.4).** Was "UNCONFIRMED and suspicious"; now kernel-verified. orangecar's
   `c_chmask=3 / p_chmask=0` yields an iso OUT endpoint and a Speaker terminal, the opposite of the
   iPhone's iso IN / Microphone. The default is now the iPhone-like `p_*` set, with orangecar's set
   kept as a selectable variant because it is the only one seen working in a car. Also added: the
   default mute/volume controls add a feature unit and an interrupt endpoint to the AudioControl
   interface, which a real iPhone does not have.
4. **`bmAttributes 0xC0` (1.4).** Bit 7 is the reserved always-one bit, not a "bus-powered" bit.
5. **`0x51` matching (2.1).** Added the catplay/orangecar difference on `wValue` and on matching.
6. **Endpoint-budget wording (3.3 rule 6)**, **expected dwc2 endpoint addresses and why
   `VIRTUAL_ADDR` must not be used (3.3 rule 2)**, and **which pieces are modules on the Pi (7)**.

### Checked and found consistent with the references

- Role and direction: we are the phone. `C0 53` (car asks, phone answers `01 00 00 00`), `40 40` and
  `40 51` (car to phone, zero-length status from the phone) are car-originated in both orangecar's
  measurements and catplay's car-side sender (`gadget_client.rs`: `get_capabilities`,
  `offer_power_capability`, `role_switch(is_carplay)` with `wValue` 1 or 0, `wIndex` 0, all with
  vendor type and device recipient). After `40 51` the phone is the host and the car owns the
  `FF/F0/00` iAP2 interface and the CDC-NCM function; the phone never instantiates `f_ncm`.
- VID/PID `05AC:12A8`, four configurations, labels, `0xC0` / 500 mA, every interface class triple,
  endpoint type and real-device address in 1.4, and `wTotalLength` 39/149/62/117: orangecar and
  catplay agree (catplay carries the audio class descriptors and the third alt setting that
  FunctionFS cannot).
- The 208-byte HID report descriptor: orangecar's `HID_REPORT` and catplay's `report_2_2_bin_1` are
  byte-identical (compared programmatically), and the generation rule in 1.5 reproduces them
  (14 + 8x9 + 4x10 + 9x9 + 1 = 208; counts little-endian in the `96 lo hi` form).
- FunctionFS blob layout, flag value `0xC3`, event numbering and size, the golden blob sizes
  (80 / 138 / 70 / 126 / 190 / 40, recomputed by hand), the wrong-direction stall returning `EL2HLT`,
  the HID class descriptor being accepted only at exactly 9 bytes, rejection of `0x24`/`0x25`,
  endpoint-address rewriting, `wIndex` rewriting for interface recipients, `ALL_CTRL_RECIP` and
  `CONFIG0_SETUP` semantics: all match `f_fs.c` in `rpi-6.12.y`.
- dwc2: `usb-role-switch` is required for the role switch to be registered,
  `allow_userspace_control = true`, `role-switch-default-mode` is read, `host`/`device`/`none`
  behave as 4.2 says, the debugfs has no writable mode file, the stock overlay sets `dr_mode = "otg"`
  and 7 TX FIFOs and does not add `usb-role-switch`, and the BCM2712 node is `usb@480000`, disabled
  by default.
- Role-switch sequence order and constants (10 ms default, 0-2000 ms accepted, 300 ms settle, 20 s /
  25 ms enumeration wait, 1500 ms / 10 ms NCM settle, 45 s grace doubling to a 60 s cap, 1000 ms off
  the bus, 200 ms poll, 50 ms read-error back-off, `RestartSec=20`), the usbcore quirk `8086:9999:ak`,
  the `cdc_ncm` patch contents (random MAC fallback, `msleep(220)`, NTB 12288 / 15224,
  `hold_apple_gadget`, version `rascar-3`), and catplay's 5000 ms probe timeouts, 100 ms watch
  poll, 2000 ms rebind debounce and status strings.
- `usb-gadget` crate: current version 1.3.0; `CustomBuilder` has `all_ctrl_recipient`,
  `config0_setup`, `ffs_no_init`, `ffs_no_mount`, `existing()`, `ffs_descriptors_and_strings()`;
  `CtrlSender::halt` / `CtrlReceiver::halt` exist; catplay pins 0.7.5 and uses `Custom` +
  `NetClass::Ncm` only for its car-side gadget.

### Disagreements between references

| Topic | orangecar | catplay | This spec |
|---|---|---|---|
| `bcdDevice` | `0x1001` (matches a captured dongle and a published dump) | `0x1602` | `0x1001`, configurable |
| `bcdUSB` declared | `0x0200` in configfs, `0x0210` on the wire (dwc3) | `0x0210` | kernel decides; see 1.1 |
| Serial string | 40 random hex, persisted | 40 chars of `00008130…` shape; notes a real phone sends 24 chars + 16 NULs | 40 hex, persisted |
| String index 4 | pad string `Apple Mobile Device` | serial + `-R` | pad string (content UNCONFIRMED to matter) |
| Config-name string indices | 5 for config 1 only (interleaved after that) | exactly 5, 6, 7, 8 | as orangecar; see 1.3 |
| Interface strings | only `Apple USB Multiplexor` on `FF/FE/02` | also `PTP` on the PTP interface and `AppleUSBEthernet` on `FF/FD/01` | as orangecar; adding the other two as FunctionFS strings is cheap and harmless |
| Full-speed bulk `wMaxPacketSize` | 64 (FS set) / 512 (HS set) | 512 in the single set used for both speeds | 64 / 512 |
| Interrupt IN `bInterval` | 8 (FS) / 7 (HS) on both PTP and HID | 10 on PTP, 1 on HID | orangecar's; catplay's are the real-device values |
| Config 2 audio | `f_uac1` with `c_*` (iso **OUT**), or bare interfaces with a 7-byte iso IN `0x05`/192/interval 1 | hand-written class descriptors, 9-byte iso **IN** `0x01`/192/interval 4 | `f_uac1` with `p_*` (iso IN) by default |
| Config 4 Apple Ethernet | alt 0 + alt 1 | alt 0 + alt 1 + alt 2 | alt 0 + alt 1 (FunctionFS limit) |
| `40 51` `wValue` | 1 = become host, 0 = stay device (ACK, no action) | phone side ignores `wValue`: any `0x51` switches | orangecar's |
| Unknown control requests | every OUT is ACKed, unknown IN is stalled | everything unknown is stalled | stall unknown vendor OUT, ACK class OUT (UNCONFIRMED which is closer to an iPhone) |
| `C0 45` | answers 1 byte `01` (inferred, never seen from a car) | stalls (no handler) | `03 03 03 00` per DiPlay's note about real iPhones (UNCONFIRMED) |
| `40 40` values | Jaguar sent `wValue=500`, `wIndex=1000`, read as mA | car side sends `mA - 500` in both fields; phone side logs `wValue + 500` | ACK and log only |
| HID class requests in device mode | SET_REPORT data is read and optionally fed to an iAP2-over-HID responder; GET_REPORT returns zeros | handled by an in-kernel iAP2-over-HID session | read and ignore |
| Gadget teardown vs role write | full configfs teardown, then delay, then `host` | unregister gadget, write `device`, then `host`, no added delay | orangecar's order |
| Role knob | dwc3 debugfs `mode` (the `usb_role` class had no `role` file on that board) | `/sys/class/usb_role/<name>-role-switch/role` | `usb_role` class on dwc2 (the debugfs route does not exist there) |
| Finding the car | any `0xFF` interface with a bulk pair on any alt setting, under the switched controller; NCM optional | alt 0 must be exactly `FF/F0/00` **and** `02/0D` **and** `0A/00` must be present | orangecar's rule with catplay's triple as the preferred match |
| Retry spacing | 20 s between whole attempts | 2000 ms rebind debounce, 1000 ms restart delay | both: >= 2 s before re-presenting, >= 20 s between whole attempts |
| Host-side link-local | kernel EUI-64 (`addr_gen_mode=0`), DAD off | fixed `fe80::1234:5678:9abc:def0`, `addr_gen_mode=1`, DAD off | see the networking spec |

Only orangecar and catplay implement this subsystem. `playport`, `carlife-to-carplay` and
`tesla-carplay` contain no USB device-phase or role-switch code, and DiPlay only has the opposite
role (an Android host talking to a real iPhone), used here for the `0x45` / `0x52` rows alone. Every
timing figure and every "what the car sends" row therefore rests on **one car** (the Jaguar) seen
through orangecar; catplay corroborates the request numbers and descriptor layout but publishes no
measurements.

### Still UNCONFIRMED after this pass

- Everything specific to Ford SYNC 4: whether it uses this role-switch path, which configuration it
  selects, whether it sends requests in configuration 0, its timings, its device identity after the
  switch, whether it cycles VBUS at the flip (section 9; this decides the single-cable power goal).
- Everything specific to the Pi 5 hardware: that the dwc2 role switch works on the USB-C connector
  with car-supplied VBUS, the UDC and role-switch names (`1000480000.usb…` is derived from the
  device-tree address, not observed), whether dwc2 reports `lpm_capable` (decides `0x0200` vs
  `0x0201`), the endpoint addresses and FIFO budget, host-mode throughput.
- Whether any head unit checks: endpoint addresses, string indices, `bcdUSB`/BOS, `bcdDevice`, the
  serial's length or shape, interface strings, interrupt intervals, the audio function's direction
  or exact class descriptors, or the missing third alt setting in config 4.
- The claim that "some iAP2 interfaces put the bulk pair on alt 1" (5.1): orangecar's scanner
  supports it, but no reference records a car that does it.
- The meaning of the `40 40` fields; the right answers to `C0 45` and `C0 52`; whether a real iPhone
  stalls or ACKs unknown vendor OUT requests.
- Whether the three `cdc_ncm` patches, the `ak` quirk, the 45 s grace and the 20 s attempt spacing
  are needed outside the Jaguar.
- `usb-gadget` crate limits listed in 8.1 (byte-exact blobs, custom string groups, one syscall per
  ep0 stage, link order) were not tested; only the existence of the listed API items was checked.
