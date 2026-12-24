# carlink-usb

The USB side of the carlink link to the Ford SYNC 4 (spec 01, and the USB and NCM parts
of specs 03-05). The Pi presents the USB identity of an iPhone, the car asks it to become
USB host (`40 51 wValue=1`), the Pi flips its controller to host, finds the car's iAP2
bulk pair and CDC-NCM function, and hands the iAP2 bytes and an IP link to the daemon.

```
device phase (Pi = iPhone)   role switch            host phase (Pi = host, car = device)
configfs + 4x FunctionFS  ->  ACK 40 51, teardown,  -> nusb: iAP2 bulk pair (FF/F0/00)
ep0 answers (ep0.rs)          role := host, verify     NCM: userspace (ncm.rs <-> TAP carlink0)
                                                       or kernel cdc_ncm netdev
                                                       HostSession { iap2, net, car,
                                                                     ended, reattached }
```

## Layout

| Module | Platform | What it is |
|---|---|---|
| `descriptors` | all | FunctionFS v2 descriptor blobs (c1, c2 HID-only, c2 legacy, c3, c4, and c3/c4 without the PTP interrupt endpoint), strings blob, 208-byte HID report descriptor, `f_uac1` attribute sets |
| `ep0` | all | `classify(setup, policy) -> Decision`: the request table of spec 01 section 2.1 (`role_switch`, `stay_device`) plus GET_DESCRIPTOR(HID) `81 06 2100`, answered with the 9-byte HID descriptor; `carry_out`: log, marker hook, then the ACK; `parse_event` for the 12-byte FunctionFS events |
| `ncm` | all | CDC-NCM encoder (`NcmEncoder`, NTB-16 used by the bridge, NTB-32 supported), checked decoder (`NcmDecoder`, accepts NTB-16 and NTB-32, zero block length tolerated), `NtbParameters` (GET_NTB_PARAMETERS reply), `rx_buffer_size` (IN buffer choice), NDP alignment (`set_ndp_alignment`), datagram alignment (`set_datagram_alignment`), batching (`fill_block`, `set_max_datagrams`) |
| `identity` | all (random: unix) | USB serial in the configured shape, pinned or persisted atomically, opt-in rotation |
| `car` | all | parses the sysfs `descriptors` blob, finds the iAP2 pair and the NCM function, builds the usbcore quirk string, reads and writes the known-cars file, formats interface lines and hex dumps |
| `boot` | all | switch marker / brown-out loop guard, UDC status strings, represent back-off, `car_saw_failure` (when the serial may rotate), `SwitchMarker` (the durable marker of one device phase) |
| `reclaim` | all | `supervise`: the host-phase supervisor with the re-claim and re-attach rules, over the `Attacher` trait; `ReattachSignal`; `Generation` and `PumpReport`: which attachment of the car a pump's report belongs to |
| `probe_log` | all | what the probe concludes: verdict on the previous run, 5 V verdict, slow-sampling warning |
| `probe_types` | all | `ProbeMode`, `ProbeReport` |
| `gadget` | Linux | configfs build (`build` -> `build_with(Layout)`, with the two fallbacks below) and teardown, FunctionFS mounts, UDC binding and unbinding, soft_connect |
| `ffs` | Linux | device-phase ep0 loop: one event per read, one syscall per answer on the same descriptor, EL2HLT stall, failure budget, stay-device latch, line sink |
| `role` | Linux | role knob discovery, `ensure_device` (write `device`, read back), set-verify-revert, usbcore quirks (one write, read-back), autoprobe, `power/control`, cdc_ncm module check |
| `host` | Linux | car discovery in sysfs (no string requests on the car, first-sighting log of every device under the controller), claim, NCM control requests, pumps, `HostCar` (the USB side of `reclaim::supervise`) |
| `tap` | Linux | `/dev/net/tun` TAP (no PI), MAC, bring-up, frame read and write |
| `driver` | Linux | `UsbLink::run`: the attempt loop of spec 01 section 6, the switch marker hook |
| `probe` | Linux | the `carlink-probe` run (ep0 log, role switch, power sampling, verdict, SIGINT/SIGTERM) |

On other targets `UsbLink::run` publishes a `LinkStatus` and returns `UsbError::Unsupported`.

## Usage

```rust
let link = carlink_usb::UsbLink::new(cfg.clone(), events.clone());
let (tx, rx) = tokio::sync::mpsc::channel(1);
tokio::spawn(link.run(tx, shutdown));
while let Some(session) = rx.recv().await {
    // session.iap2: BytePipe to the iAP2 driver
    // session.net:  NetLink (TAP "carlink0", or the kernel netdev in kernel mode;
    //               empty when the car has no NCM function)
    // session.car:  CarUsbInfo (first-contact log)
    // session.ended: watch for HostEnd::{Disconnected, TransferError, Shutdown}
    // session.reattached: HostReattach { generation, iap2, net } after each re-claim
}
```

Keep the `HostSession` alive for the whole host phase and loop over `reattached` as shown in
`docs/ARCHITECTURE.md` section 5.2. Dropping it, or closing the current `iap2` pipe, ends the
pumps and the host phase; the driver then reverts the role.

## Host phase: recovery

* A stalled or failed bulk transfer is retried after `clear_halt`. `usb.transfer_retries`
  failures in a row end that pump; a transfer that fails because the device is gone ends it
  at once.
* A pump that ends, or a car device that disappears from sysfs, drops the attachment: the
  pumps are stopped, both of our ends of the byte pipe are closed and the interfaces are
  released, in that order and before anything else. The consumer sees its pipe close. Then,
  for up to `usb.reattach_wait_ms`, the crate waits for a configured device with the iAP2 pair
  under the controller and tries to claim it; a claim that fails (the stale sysfs node of the
  device that just left, or a car that is still enumerating) is retried every
  `usb.car_enum_poll_ms`. The role is not touched.
* A re-claimed car gets new pumps on a **fresh** byte pipe, which goes out as a `HostReattach`
  on `HostSession::reattached` (`generation` counts from 1). The TAP and its index stay the
  same in userspace NCM mode; in kernel mode the netdev is looked up again. The log line says
  "iAP2 link must restart".
* No device within the wait ends the session as `Disconnected`; a device that cannot be
  claimed within it ends it as `TransferError`, and so does a lost pump after
  `usb.reattach_max` re-claims. `ended` is set before the `reattached` channel closes.
* The first claim is retried in the same way for 1 s: the kernel shows a device before its
  configuration is selected and all interface nodes exist. A device without a
  `bConfigurationValue` is not claimed yet.
* Every attachment has a generation number that its pumps send with their end report. The
  supervisor ignores reports of an older generation, so a pump of the replaced attachment
  that reports late cannot end the re-claimed session.
* The optional interrupt IN endpoint of the iAP2 interface is polled and its data discarded.
  Its task is aborted with the other pumps when the attachment is dropped.
* A frame from the car that is shorter than 14 bytes or longer than 1518 bytes is dropped,
  as is a frame the TAP refuses. Drops are counted and logged at most once per second. Only
  `EBADF`/`ENODEV` from the TAP end the pump.

## NCM modes (`usb.ncm`)

* `userspace` (default): the bridge claims the car's NCM control and data interfaces, sends
  `GET_NTB_PARAMETERS` and `SET_NTB_INPUT_SIZE` on the control interface (1 s timeout each),
  selects the data alternate setting after `usb.ncm_alt_setting_delay_ms`, then sends
  `SET_ETHERNET_PACKET_FILTER` (0x000F). Both size requests are best effort and a failure is
  logged.
  The IN buffer (`ncm::rx_buffer_size`, always whole packets) depends on whether the car took
  `SET_NTB_INPUT_SIZE`, which NCM 1.0 makes optional:
  * accepted: `min(usb.ncm_rx_ntb_max, dwNtbInMaxSize)`;
  * refused: the car keeps sending blocks of its own size, so the buffer is the car's
    `dwNtbInMaxSize`, or 65536 bytes when `GET_NTB_PARAMETERS` failed too or gave 0, clamped
    to 2048..=65536. One warning line gives both sizes. A car that declares more than 65536
    and refuses a smaller size gets an error line: its larger blocks overflow the transfer,
    and `usb.ncm = "kernel"` is the thing to try.

  One IN buffer is reused for the life of the pump; a zero-length transfer is skipped.
  The transmit cap is `min(usb.ncm_tx_ntb_max, dwNtbOutMaxSize, 65535)`. The NDP of each
  block we send starts at the first offset after the NTH that satisfies the car's
  `wNdpOutAlignment` (powers of two from 4 to 64; anything else is logged and 4 is used).
  Datagrams start where the car's `wNdpOutDivisor` and `wNdpOutPayloadRemainder` ask for them.
  Those describe the frame's payload, so the 14-byte Ethernet header is subtracted, as the
  Linux `cdc_ncm` driver does: a car that declares (4, 0) gets datagrams at 2 modulo 4. Values
  that cannot be used are logged and 4-byte alignment is used.
  All frames that are waiting on the TAP go into one block, up to the transmit cap and the
  car's `wNtbOutMaxDatagrams` (at most 40); a single frame is sent at once. The USB transfer
  buffer is reused.
  Blocks that are an exact multiple of the OUT endpoint's max packet get one zero byte of
  short-packet padding. The kernel `cdc_ncm` driver must not bind the car first (see Deploy
  pieces).
* `kernel`: the bridge does not claim the NCM interfaces. After iAP2 is claimed it polls up
  to `usb.ncm_settle_timeout_ms` for the `cdc_ncm` netdev on the car's control or data
  interface, and takes its name, `ifindex` and MAC from `/sys/class/net`. On timeout the
  session starts without an IP link and a warning is logged.

## The probe (first run in the truck)

```text
sudo carlink-probe --no-switch            # ep0 log, ACK, stay a device for the power window, exit
sudo carlink-probe --switch               # also flip to host and list the car
sudo carlink-probe --config /etc/carlink/carlink.toml --switch
```

Each line is written to stderr, and fsynced to `usb.power.probe_log_path`. The ep0 requests
and answers, the FunctionFS events and the UDC state changes are in the file too. Lines look
like:

```
t=1234ms ep0 c1 bm=40 req=51 wValue=0001 wIndex=0000 wLength=0 -> ack (role_switch_request) ROLE SWITCH
t=1261ms ack 40 51 wValue=1 answered; role switch requested
t=1272ms sample ext5v=4.9871V throttled=0x0
t=1893ms car 05ac:12a8 at /sys/bus/usb/devices/1-1 ...
t=1893ms car-if if 0 alt 0 class ff/f0/00 eps [...]
t=3251ms window-complete samples=52 mean_interval_ms=38.4
t=3258ms warning power was sampled every 38.4 ms, not every 10 ms (usb.power.probe_sample_ms); a dip shorter than 38.4 ms can be missed
```

The numbers above are an illustration, not a measurement. Every device seen under the
controller is logged once (`sighting`), matching or not, with its descriptors as hex (first
1024 bytes).

At the next start the probe reads the last 64 KiB of the previous log and judges the lines
after the last `start`:

* The `ep0 ... ROLE SWITCH` line is on disk before the ACK goes out. That line, or the `ack`
  line written after the ACK, without a `window-complete` means the last run died inside the
  window (the car cut power).
* A `window-complete` without a `verdict` means power was lost, or the probe was killed, after
  the window.
* A request that the car cancelled before the ACK (`ep0 ROLE SWITCH CANCELLED ...`) does not
  count as a role switch.
* A last line that the power cut left incomplete is ended first, so the new `start` line stands
  on its own.

Sampling starts right after the ACK, before the `ack` line is written. Each sample starts one
process (`vcgencmd pmic_read_adc EXT5V_V`); the throttle flags are read with every tenth sample
and repeated in between. When the real interval is more than three times
`usb.power.probe_sample_ms`, a `warning` line and the summary say so. A run that could not read
EXT5V_V reports the 5 V verdict as UNKNOWN, not as good.

`SIGINT` and `SIGTERM` stop a run cleanly, also during the scan for the car in `--switch` mode
(checked every 50 ms). In `--no-switch` mode the ep0 files stay open until the power window is
over, so the gadget stays bound.

## Configuration (`[usb]`, `[usb.identity]`, `[usb.power]`)

Owned by `carlink-core` (`config/link.rs`). Keys this crate reads:

* `usb.enabled` (false: publishes `Idle` with a detail and does nothing), `usb.configfs_root`,
  `usb.functionfs_root`, `usb.gadget_name`, `usb.udc` (auto-discovered when unset),
  `usb.role_switch` (`auto`, `usb_role_class`, `path`), `usb.role_switch_path`.
* `usb.uac1_enabled`, `usb.uac1_direction` (`iphone`: iso IN, the six attributes of spec 01
  section 3.4; `orangecar`: iso OUT, exactly `c_chmask`, `c_ssize`, `c_srate`, `p_chmask`,
  with the kernel's mute and volume defaults as on the Jaguar).
* `usb.hide_carplay`, `usb.usbmux_mode_reply`, `usb.unknown_vendor_out`,
  `usb.role_switch_on_any_value` (true: every `40 51` value switches, wValue 0 included,
  as catplay does; false: only wValue 1 switches).
* Timers: `role_switch_grace_ms` (45 s, at least 500 ms), `represent_off_ms` (1 s),
  `ack_to_host_delay_ms` (10 ms, at most 2 s, measured from the ACK), `car_enum_timeout_ms`
  (20 s), `car_enum_poll_ms` (25 ms, at least 5), `attempt_spacing_ms` (20 s).
* Recovery: `reattach_wait_ms` (1500), `reattach_max` (3), `transfer_retries` (3).
* `usb.ncm` (`userspace` or `kernel`), `usb.tap_name`, `usb.ncm_settle_timeout_ms` (1500, kernel
  mode), `usb.ncm_alt_setting_delay_ms` (220), `usb.ncm_rx_ntb_max` (12288, the IN request
  cap), `usb.ncm_tx_ntb_max` (15224).
* `usb.car_device_ids`: VID:PID pairs that get the `ak` usbcore quirk (string fetch and no
  LPM). It no longer filters discovery; the car is recognised by interface classes only.
* The known-car list: VID:PID pairs seen in host phase are written to
  `usb.known_cars_path` (`/var/lib/carlink/known_cars` by default), one `vvvv:pppp` per line.
  Every listed car gets the quirk before the next attempt. The seed car `8086:9999` is always
  included.
* `usb.identity.*`: `vendor_id`, `product_id`, `bcd_device` (`0x1001`), strings, `serial`
  (pinned), `serial_format` (`hex40`, `modern24`, `short17`), `serial_path`,
  `rotate_serial_on_failure` (off; when on, only after a failure the car watched: it had
  ACK-reached the role switch, or the gadget had been re-presented, and the session did not
  reach the hand-off. A gadget build error or a missing role knob never rotates),
  `publish_serial_r_string`
  (string index 4 becomes the serial plus `-R`), `max_power_ma`.
* `usb.power.*`: `probe_log_path`, `probe_sample_ms` (10), `probe_window_ms` (2000),
  `brownout_loop_limit` (3), `switch_marker_path`. `usb.power.supply` is read by this crate:
  with `car_vbus` (the default) a marker at the limit stops presenting; with
  `car_vbus_holdup` or `separate5v` it is logged and the gadget is presented again.
  `usb.power.defer_heavy_work` is read by the daemon.

## Power and the role-switch marker

The switch marker (the consecutive brown-out count, 0 after a clean start) is written on the
ep0 thread **before the ACK of `40 51`** goes out: temporary file, fsync, rename, directory
fsync. The car may cut VBUS as soon as it sees the ACK, and by then the marker is on disk. The
time this took is logged; above 50 ms (the USB 2.0 limit for such a request) it is a warning.
If the marker cannot be written (read-only or missing directory) an error line says the
boot-loop guard is not armed, and the ACK and the switch go on: the car asked for it.

If the car cancels the request while the marker is being written (a bus reset or a newer
request; the ACK then fails with `EIDRM`), it saw no ACK, so the role is not flipped and the
device phase goes on. The marker stays on disk, so a repeated request is ACKed at once. When
the car does not repeat it, the marker is removed at the next re-presentation.

After the ACK the driver tears the gadget down on a blocking thread, waits out the rest of
`ack_to_host_delay_ms` and flips the role. The marker is removed once the host phase is up,
when the switch is undone, on a shutdown that arrives during the switch or the enumeration wait
(a clean stop is not a brown-out), and when the device phase fails after writing it. A device
phase that ends without a role-switch request leaves the marker of an earlier start alone,
because no flip has shown since that the power holds. The removal is made durable too; after a
successful switch that fsync runs in the background, once the session was handed over.

The UDC and the role knob are looked up once, before presenting, and the knob is reused at
the flip. Without a role knob nothing is presented. File, sysfs and configfs work runs on
blocking threads, except the TAP frame reads and writes (they never block) and one `exists()`
on the car's sysfs directory every half second. The car is added to the known-car list after the session
was handed to the daemon, in the background, so that write is outside the car's start-up
window. A shutdown during the wait for the car or during the claim reverts the role to
device before returning.

Found at start with count >= `brownout_loop_limit` under `car_vbus`, the driver stops
presenting, publishes a `Backoff` status and the toast "Car cut USB power at the role
switch: hold-up hardware or a separate 5 V feed is needed", and keeps the marker so the
next start refuses too. The status detail names the reset step: delete `usb.power.switch_marker_path`
(the marker) or change `usb.power.supply` to a supply with a bridge.

## Gadget fallbacks

`gadget::build` is the single entry point; it calls `build_with(usb, serial, udc, Layout)`.

* UDC bind refused: the error is logged, the gadget is torn down and built once more
  without the PTP interrupt IN endpoint in configurations 3 and 4 (blobs of 112 and 176
  bytes; spec 01 section 3.3 rule 6, the endpoint budget). A loud warning names the
  fallback. Once the reduced layout has bound, later builds in the same process start with
  it. The errno is not inspected: any bind failure gets the one retry.
* `f_uac1` not usable (`mkdir functions/uac1.aud` or one of its attribute writes fails, for
  example because `usb_f_uac1` is missing): a warning is logged, the function directory is
  removed and configuration 2 is built with the legacy bare audio descriptors, as with
  `usb.uac1_enabled = false`.

## Deploy pieces

* `deploy/overlays/carlink-dwc2.dts`: the dwc2 overlay with `usb-role-switch` (not built here).
* `deploy/modprobe.d/carlink-cdc-ncm.conf`, for `/etc/modprobe.d/`: `blacklist cdc_ncm` and
  `install cdc_ncm /bin/false`, so the kernel driver does not bind the car's NCM interfaces
  first. Install it only with `usb.ncm = "userspace"`; with `"kernel"` it must not be present.
  The bridge warns at each role switch when `cdc_ncm` is loaded in userspace mode.
* `deploy/modules-load.d/carlink.conf`, for `/etc/modules-load.d/`: `libcomposite`, `usb_f_fs`,
  `usb_f_uac1` and `tun`.

## Tests

`cargo test -p carlink-usb` runs the platform-neutral modules on Windows (127 tests): descriptor
blob sizes and layouts (the reduced c3/c4 included), the exact `f_uac1` attribute sets, the
NDP and datagram alignment, batching without loss, the IN buffer size for the four
SET_NTB_INPUT_SIZE cases, the serial-rotation rule, the 208-byte HID report, the request table
of spec 01 section 2.1 (with `stay_device` and the wValue rules), the marker being on disk when
the ACK is sent, NTB round trips and padding, the GET_NTB_PARAMETERS parser, malformed-NTB
handling (including a fuzz-style loop that must not panic), serial generation and persistence,
descriptor parsing of truncated input and of the active configuration, iAP2 selection, quirk
merging with foreign entries, the known-cars file, interface lines and hex dumps, the boot-loop
guard across three consecutive brown-outs, the probe verdicts, the content of the two deploy
files, and the whole re-attach contract (`reclaim::supervise`) against a scripted car.

The Linux modules (`gadget`, `ffs`, `role`, `host`, `tap`, `driver`, `probe`) have never
executed. Their only tests are pure helpers (paths, MAC and netdev parsing, the frame limits,
the drop-log rate limit, the transfer-failure budget, quirk and NCM warnings, the gadget
layouts, the probe's stop-aware sleep), and those run only on a Linux host.

Cross-check: `cargo check -p carlink-usb --target aarch64-unknown-linux-gnu --all-targets`.

## Needs testing in the truck or on the bench

Every item is an assumption from spec 01 or the references; see spec 01 section 11.

1. Bench (Linux PC): `lsusb -v -d 05ac:12a8` shows four configurations at high speed, and
   `C0 53` -> `01 00 00 00`, `40 40`, `40 51 wValue=1` drops the device.
2. `bcdUSB`: dwc2 reports `0x0200` or `0x0201` (never `0x0210`); whether SYNC 4 cares.
3. The dwc2 role-switch knob name (`<udc>-role-switch`), and whether `host` sticks with
   car-supplied VBUS. The overlay must be loaded.
4. Endpoint addresses after FunctionFS autoconfiguration (spec 01 section 3.3 rule 2) and the
   endpoint budget of config 4 (rule 6). A bind failure makes `gadget::build` retry once
   without the PTP interrupt endpoint in configs 3 and 4; whether that fallback fires, and
   whether the car accepts the reduced layout, shows in the log.
5. `f_uac1` direction (`iphone` versus `orangecar`), whether the car looks at config 2 at
   all, and the legacy-c2 fallback when `usb_f_uac1` is missing (never exercised).
6. VBUS across the flip: `carlink-probe --switch`, verdict line, and the marker behaviour
   after a deliberate brown-out.
7. Car's VID:PID, interface table and alt settings (`car if` lines in the log), and whether
   the `ak` usbcore quirk is needed. Quirks are written before every attempt; the car is
   added to `known_cars` after its first sighting.
8. The NCM bridge: the car's reply to GET_NTB_PARAMETERS (`dwNtbInMaxSize`,
   `wNdpOutAlignment`) and whether it accepts SET_NTB_INPUT_SIZE (if not, the IN buffer
   follows the car's size) and SET_ETHERNET_PACKET_FILTER; the TAP gets a link and frames
   flow; that it accepts several datagrams per block and the datagram alignment. If the link is
   unreliable, the next step is the kernel mode.
9. Reconnect: ignition off and on, cable pulled, `UNBIND`/`SUSPEND` events, the re-claim after
   a car re-presents within `reattach_wait_ms`, and the re-presenting back-off (`soft_connect`).
10. Serial: whether the car latches a failed serial (then set `rotate_serial_on_failure`).
11. Whether the car sends requests in configuration 0 and the cold-start timing of `40 51`.
12. How long the marker write holds up the ACK of `40 51` on the Pi's SD card (logged), and
    whether the car tolerates it (a `ROLE SWITCH CANCELLED` line says that it did not wait).

## Known gaps

* Not run here: anything that needs a real UDC, configfs, FunctionFS, sysfs or nusb device.
  The Linux code type-checks and passes clippy for `aarch64-unknown-linux-gnu`; it has not run.
* `modern24` serials are 24 characters: `00008030` followed by 16 uppercase hex digits, no
  dash (the UDID of a modern iPhone without its dash, spec 01 section 1.2). The chip part
  `8030` is fixed.
* `short17` is 17 hex characters; the real commercial-dongle shape is not known.
* The NTB-32 encoder exists for the tests and the decoder accepts it; the bridge never
  negotiates it.
* `carlinkd` does not consume `reattached` yet; until it does, a re-claimed car has no iAP2 link.
