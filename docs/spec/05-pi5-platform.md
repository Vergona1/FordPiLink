# 05 - Raspberry Pi 5 platform specification

Scope: everything the implementers need to know about the Raspberry Pi 5 (8 GB, Raspberry Pi OS
Trixie 64-bit) as the hardware/OS platform for the CarPlay-sender program: USB device mode on the
USB-C port, power from the car's USB data port, H.264 encoding, headless rendering/capture/touch
injection, boot time and power-cut survival, and Wi-Fi/Bluetooth coexistence.

Research date: 2026-12-23. Every fact carries a source. Three confidence levels are used:

- **CONFIRMED** - read directly in an official document, kernel source, or package index (URL given).
- **REPORTED** - from a forum/blog/reference-project measurement; plausible but not authoritative.
- **UNCONFIRMED** - inferred by the author, or could not be verified. Must be tested on hardware
  before anything is built on top of it.

Reference-project paths are relative to
`<local reference clones, not in this repo>`.

---

## 0. Headline findings (read this first)

1. **Gadget mode on the Pi 5 USB-C port works and is officially supported**, using the SoC's DWC2
   controller, and the stock Trixie kernel has everything needed (configfs, libcomposite, FunctionFS,
   NCM) - no kernel rebuild. (Section 1.)
2. **Powering the Pi 5 through that same cable from the car is the weakest point of the whole
   design.** A Pi 5 idles at about 3 W (0.6 A) and peaks near 10 W (2 A). A plain USB 2.0 data port
   guarantees only 0.5 A. Whether the Bronco's port gives enough is UNCONFIRMED and must be measured
   before anything else. Raspberry Pi itself warns about this exact configuration. (Section 2.)
3. **Wired CarPlay needs a USB role switch** - the "phone" enumerates as a device, the car sends a
   vendor request, and the phone then becomes USB *host* on the same port
   (`orangecar/docs/protocol.md` section 2; `orangecar/docs/hardware.md` line 78). The stock `dwc2`
   overlay does **not** expose a runtime role switch. The driver supports one, but it needs a custom
   device-tree overlay and nobody appears to have published a Pi 5 result. This is the single biggest
   UNCONFIRMED platform risk. (Section 1.6.)
4. **No hardware H.264 encoder exists on the Pi 5**, but software x264 is cheap: 1080p30 costs
   60-90 % of *one* core in low-latency mode (official measurement). (Section 3.)
5. Trixie ships labwc 0.20 / wlroots 0.20, which has the headless backend, `wlr-screencopy` and the
   newer `ext-image-copy-capture`; touch must be injected through `uinput` because there is no
   virtual-touch Wayland protocol. (Section 4.)
6. The car cuts power with no warning on every drive. Root must be read-only. (Section 5.)

---

## 1. USB device (gadget) mode on the USB-C port

### 1.1 Hardware facts

| Fact | Status | Source |
|---|---|---|
| The four USB-A ports hang off the RP1 chip (PCIe-attached xHCI) and are host-only; they cannot do gadget mode. | CONFIRMED | RP white paper "Using OTG mode on Raspberry Pi SBCs" (RP-009276-WP-1), p.4 |
| The SoC's native DWC2 OTG controller is wired to the USB-C *power* connector. That is the only gadget-capable port. | CONFIRMED | same, p.4 |
| There is no OTG_ID line on Pi 4/5, so the role cannot be auto-detected; it must be forced by device tree. | CONFIRMED | same, p.4 note |
| DWC2 is a USB 2.0 controller: high-speed (480 Mbit/s) maximum. No SuperSpeed. | CONFIRMED (driver Kconfig text "Dual Role Hi-Speed USB controller") | `drivers/usb/dwc2/Kconfig`, raspberrypi/linux `rpi-6.18.y` |
| Device-tree node: `usb: usb@480000`, `compatible = "brcm,bcm2835-usb"`, `status = "disabled"` by default. | CONFIRMED | `arch/arm64/boot/dts/broadcom/bcm2712-ds.dtsi` line 359, `rpi-6.12.y` |
| Early Pi 5 firmware could not start DWC2 (`dwc2_core_reset: HANG! Soft Reset timeout`, probe error -16). Fixed December 2023 by a kernel change plus a bootloader EEPROM update. Any current EEPROM is fine. | CONFIRMED | https://github.com/raspberrypi/bookworm-feedback/issues/77 |

White paper URL:
https://pip-assets.raspberrypi.com/categories/685-app-notes-guides-whitepapers/documents/RP-009276-WP-1-Using%20OTG%20mode%20on%20Raspberry%20Pi%20SBCs.pdf

### 1.2 Does it work while powered through the same port from the host?

**Yes.** Raspberry Pi's own documentation describes exactly this: "Raspberry Pi 4 and 5 will usually
draw power from the host via the USB cable, so there may be limitations on available current"
(OTG white paper, p.12 footnote). The official Trixie feature "USB gadget mode" (blog post below)
runs a Pi 5 as a USB Ethernet gadget from a laptop port over one cable, and says the port then works
"exclusively as USB networking + power input".

- https://www.raspberrypi.com/news/usb-gadget-mode-in-raspberry-pi-os-ssh-over-usb/

The same post warns that weak host ports cause "reboots or USB link drops" and recommends a powered
hub for Pi 4/5. The white paper's own step-by-step instead powers the Pi 5 through the GPIO header
and leaves USB-C for data only. Both are relevant to section 2.

### 1.3 Required configuration

`/boot/firmware/config.txt` (in the `[all]` section, or `[pi5]`):

```
dtoverlay=dwc2,dr_mode=peripheral
```

- `dr_mode` accepts `host`, `peripheral` or `otg`. The overlay's built-in default is `otg`.
  CONFIRMED: `arch/arm/boot/dts/overlays/dwc2-overlay.dts` and `overlays/README` (entry "dwc2"),
  `rpi-6.18.y`.
- Maintainer guidance: use `peripheral` for gadget work and `host` for host work; avoid plain `otg`
  because there is no ID pin. (bookworm-feedback issue 77.)
- No `-pi5` suffix is needed on the overlay name. (issue 77.)
- **For this project `dr_mode=peripheral` is only enough for bring-up of the first (device) phase.**
  The final product needs the custom overlay in section 1.6.

`cmdline.txt`: **nothing is required.** Old guides add `modules-load=dwc2,g_ether`; do not. `dwc2` is
built into the kernel (`CONFIG_USB_DWC2=y`) and the legacy `g_*` modules must not be loaded because
they would occupy the UDC.

Do **not** enable the stock `rpi-usb-gadget` package. It is pre-installed on Raspberry Pi OS Trixie
images from 2025-10-20 onward, is off by default, and when turned on it builds its own
RNDIS+ECM configfs gadget and binds the UDC (https://github.com/raspberrypi/rpi-usb-gadget, current
archive version 1.0.6). At start-up the program must check that
`/sys/kernel/config/usb_gadget/` contains no foreign gadget with a non-empty `UDC` file and refuse
to continue (with a clear log line) if one exists. The exact "off" command of that package is
UNCONFIRMED; `systemctl disable --now rpi-usb-gadget.service` is the fallback.

### 1.4 Kernel support in stock Trixie (no rebuild needed)

Current Trixie kernel package: `linux-image-rpi-2712` version `1:6.18.65-1+rpt1`
(https://archive.raspberrypi.com/debian/dists/trixie/main/binary-arm64/Packages.gz, read 2026-12-23).

From `arch/arm64/configs/bcm2712_defconfig`, identical in `rpi-6.12.y` and `rpi-6.18.y`
(https://github.com/raspberrypi/linux):

| Option | Value | Meaning for us |
|---|---|---|
| `CONFIG_USB_DWC2` | `y` | Controller driver built in. Mode choice defaults to dual-role (host + gadget code both present). |
| `CONFIG_USB_GADGET` | `y` | Gadget core built in. |
| `CONFIG_USB_CONFIGFS` | `m` | Module is named `libcomposite`; `modprobe libcomposite` creates `/sys/kernel/config/usb_gadget`. |
| `CONFIG_USB_CONFIGFS_F_FS` | `y` | FunctionFS (`functions/ffs.<name>`) for the custom iAP2 interface. |
| `CONFIG_USB_CONFIGFS_NCM` | `y` | CDC-NCM function (`functions/ncm.<name>`). |
| `CONFIG_USB_CONFIGFS_F_UAC1/2`, `F_HID`, `ECM`, `RNDIS`, `ACM`, `MASS_STORAGE` | `y` | Available, not needed. |
| `CONFIG_USB_NET_CDC_NCM` | `m` | *Host-side* NCM driver, needed after the role switch (section 1.6). |
| `CONFIG_USB_MON` | `m` | `usbmon` for debugging captures. |
| `CONFIG_INPUT_UINPUT` | `m` | Virtual touchscreen (section 4.4). |
| `CONFIG_SND_ALOOP` | `m` | ALSA loopback, if audio capture needs it. |
| `CONFIG_OVERLAY_FS` | `m` | Read-only root (section 5). |
| `CONFIG_UDMABUF` | `y` | Optional DMA-BUF tricks for capture. |
| `CONFIG_PREEMPT` | `y` | Full preemption; good for audio/video latency. |
| `USB_RAW_GADGET`, `DRM_VKMS` | not set | Raw Gadget and the virtual KMS driver are not available without building a module. |

configfs is already mounted at `/sys/kernel/config` on Raspberry Pi OS (OTG white paper, p.7).

### 1.5 Gadget layout, endpoints and limits

The gadget this project needs (learned from `catplay/usb/catplay_iap2_usb_gadget/src/gadget/gadget.rs`
lines 76-119) is one configuration with two functions:

| Function | Interfaces / endpoints | configfs |
|---|---|---|
| iAP2 | 1 interface, class 0xFF, subclass 0xF0, protocol 0x00, string "iAP Interface"; 1 bulk OUT + 1 bulk IN | `functions/ffs.iap2` (FunctionFS, descriptors written by the program to `ep0`) |
| CDC-NCM | control interface with 1 interrupt IN, data interface with 1 bulk IN + 1 bulk OUT | `functions/ncm.usb0` |

Total: 3 IN + 2 OUT endpoints besides EP0. The device-level class, vendor/product IDs and strings
belong to the USB/iAP2 spec, not this one.

Controller limits:

- The stock overlay configures the DWC2 FIFOs as `g-rx-fifo-size = <558>`, `g-np-tx-fifo-size = <32>`,
  `g-tx-fifo-size = <512 512 512 512 512 256 256>` (units: 32-bit words). That is **seven dedicated
  IN FIFOs**, i.e. at most seven IN endpoints besides EP0. CONFIRMED: `dwc2-overlay.dts`, `rpi-6.18.y`.
- We use three. There is room for one more function (for example a second FunctionFS interface)
  but not for a large composite. A kernel mailing-list thread describes the BCM283x core as having
  8 endpoints and 4080 words of FIFO space in total
  (https://lists.infradead.org/pipermail/linux-rpi-kernel/2017-May/006307.html). Whether the BCM2712
  instance is identical is UNCONFIRMED; read `/sys/kernel/debug/usb/<udc>/hw_params` on the board.
- A 512-word FIFO holds four 512-byte high-speed bulk packets. NCM throughput on DWC2 is far above
  the 3-10 Mbit/s this project needs. No tuning expected.
- High-speed only. `bcdUSB` must be 0x0200.

Runtime procedure (behavioural contract for the implementers):

1. `modprobe libcomposite` (or list it in `/etc/modules-load.d/`).
2. Find the UDC by listing `/sys/class/udc/`. **Never hard-code the name.** It derives from the
   device-tree address: current DTS (`reg = <0x10 0x00480000>`) gives `1000480000.usb`
   (UNCONFIRMED on hardware), while a 2023 kernel log shows `107c480000.usb` (issue 77).
3. Create the gadget directory tree, the two functions, link them into `configs/c.1`.
4. Mount FunctionFS (`mount -t functionfs iap2 <dir>`), open `ep0`, write descriptors and strings.
5. Only then write the UDC name into the gadget's `UDC` file. Binding fails with `ENODEV`/`EBUSY`
   if FunctionFS descriptors are not written yet - so the bind order doubles as a readiness gate:
   the car never sees a device the program is not ready to serve.
6. Bus state is readable at `/sys/class/udc/<udc>/state` (`not attached`, `default`, `addressed`,
   `configured`, `suspended`). Poll or `inotify`-watch it for cable/ignition events.

In Rust the `usb-gadget` crate does steps 1-5 (configfs + FunctionFS "custom" functions + NCM,
tokio support); `catplay` uses version 0.7.5 (`catplay/usb/catplay_iap2_usb_gadget/Cargo.toml`
line 7). Its licence must be checked by the implementers (UNCONFIRMED here).

### 1.6 Role switch to USB host (largest open risk)

Why it matters: per `orangecar/docs/protocol.md` (table at lines 177-179 and section 2), a wired
CarPlay head unit sends vendor control request `bmRequestType 0x40, bRequest 0x51, wValue 1`
("become host") about a second after enumeration; the phone must then turn its port into a USB
**host** and the car re-appears as a USB **device** offering iAP2 + NCM. The car keeps supplying
VBUS throughout. The protocol spec owns the details; the platform question is whether the Pi 5 port
can change role at runtime.

What the kernel offers (CONFIRMED in source, `rpi-6.18.y`):

- `CONFIG_USB_DWC2` unconditionally selects `USB_ROLE_SWITCH` (`drivers/usb/dwc2/Kconfig`).
- `drivers/usb/dwc2/drd.c` registers a role switch **only if the device-tree node has the boolean
  property `usb-role-switch`**, with `allow_userspace_control = true`. It honours
  `role-switch-default-mode`. A request for a role that contradicts a fixed `dr_mode` is ignored,
  so `dr_mode` must be `otg`.
- With that property present, sysfs exposes `/sys/class/usb_role/<dev>-role-switch/role`; writing
  `host` or `device` switches the controller (session-valid override plus forced mode).
- The stock `dwc2` overlay sets neither property and only exposes `dr_mode` and two FIFO sizes as
  parameters. So a **custom overlay is required**.

Custom overlay the project must ship (original text, compile with
`dtc -@ -I dts -O dtb -o /boot/firmware/overlays/carlink-usb.dtbo carlink-usb.dts`, then
`dtoverlay=carlink-usb` instead of `dtoverlay=dwc2,...`):

```
/dts-v1/;
/plugin/;
/ {
    compatible = "brcm,bcm2712";
    fragment@0 {
        target = <&usb>;
        __overlay__ {
            compatible = "brcm,bcm2835-usb";
            dr_mode = "otg";
            usb-role-switch;
            role-switch-default-mode = "peripheral";
            g-np-tx-fifo-size = <32>;
            g-rx-fifo-size = <558>;
            g-tx-fifo-size = <512 512 512 512 512 256 256>;
            status = "okay";
        };
    };
};
```

Status: **UNCONFIRMED on Pi 5 hardware.** No published report of runtime role switching on the Pi 5
USB-C port was found. Things that must be verified in the first hardware session, in this order:

1. With the overlay, does `/sys/class/usb_role/*/role` appear, and does the gadget still enumerate
   (default role = device)?
2. After writing `host`, does the DWC2 host controller enumerate a device attached through a C-to-A
   adapter while the Pi is powered from elsewhere?
3. Same, but with VBUS supplied by the far end (the real car case). The Pi 5 USB-C port is a power
   *input*; it is assumed it never drives VBUS in host mode (the far end must). If the Pi tried to
   source VBUS it would fight the car's supply. UNCONFIRMED; check with a meter before connecting
   to the car. (`orangecar/docs/hardware.md` line 154 gives the same "do not back-feed VBUS" rule
   for its board.)
4. Does switching `host` -> `device` work repeatedly without a reboot (needed for re-plug handling)?

Fallbacks if the sysfs role switch does not work: (a) unbind/rebind the `dwc2` platform driver after
applying a runtime overlay with a different `dr_mode` (slow, UNCONFIRMED); (b) patch/out-of-tree
build of the driver. `orangecar` used a debugfs `mode` file, but that exists only for DWC3
(`orangecar/docs/protocol.md` lines 238-255), not DWC2.

Related host-side note: after the switch the Pi needs the *host* NCM driver. It is in the stock
kernel as module `cdc_ncm`. `orangecar` found the stock driver failed against its car and ships a
patch built out-of-tree (`orangecar/kernel/cdc_ncm/`, described in `docs/protocol.md` section 4).
If this project needs the same, the Pi requires the matching `linux-headers-rpi-2712` package and a
DKMS-style rebuild on every kernel update - one more reason to pin the kernel version (section 5.4).

---

## 2. Power from the car's USB data port

### 2.1 How the Pi 5 treats its supply

All CONFIRMED from the Raspberry Pi white paper "USB Power Delivery on Raspberry Pi 5"
(RP-009856-WP-1, March 2026):
https://pip-assets.raspberrypi.com/categories/685-app-notes-guides-whitepapers/documents/RP-009856-WP-1-USB%20Power%20delivery%20on%20Raspberry%20Pi%205.pdf

- The Pi 5 only ever uses 5 V. It asks a USB-PD source for the optional 5 V / 5 A profile; higher
  voltages are ignored.
- "If USB PD is not present on the supply, the Raspberry Pi SBC will assume a 5V 3A supply by
  default." **There is no boot refusal** for a non-PD or weak source: the board simply starts.
- Without a detected 5 A supply the firmware (a) limits the four USB-A ports to **600 mA total**
  instead of 1.6 A, (b) disables booting *from USB storage*, (c) shows a desktop warning. None of
  these hurt this project: nothing is plugged into the USB-A ports and boot is from SD.
- `PSU_MAX_CURRENT` (bootloader EEPROM): "instructs the firmware to skip USB Power Delivery
  negotiation and assume ... the given current rating", typically 3000 or 5000.
- `usb_max_current_enable=1` (config.txt): raises the USB-A budget to 1.6 A. It is set automatically
  when 5 A is negotiated or `PSU_MAX_CURRENT=5000`. **Leave it at 0** - a higher downstream budget
  only lets a peripheral pull more from the car.
- The Pi never measures what the source can really give. If the car cannot deliver the current the
  board draws, the 5 V rail sags; that is the failure mode to design for.

The Pi 5 has no mechanism to read the Type-C current advertisement and limit itself. Software must
keep consumption low by construction.

### 2.2 What a car data port supplies

| Source type | Guaranteed current at 5 V | Power |
|---|---|---|
| USB 2.0 standard downstream port | 0.5 A | 2.5 W |
| USB BC 1.2 charging downstream port (data + charge) | 1.5 A | 7.5 W |
| USB-C port, Rp = 1.5 A | 1.5 A | 7.5 W |
| USB-C port, Rp = 3.0 A | 3.0 A | 15 W |

Evidence for cars (all REPORTED, none for the 2022 Bronco specifically):

- A CarPlay head unit announced a 2100 mA charging budget to its "phone" over iAP2
  (`orangecar/docs/hardware.md` line 150, a Jaguar).
- Ford SYNC 3 media hubs are reported to supply about 1.5 A and to shut the port down above roughly
  2.1 A, needing a reset (https://www.fordedgeforum.com/topic/30410-usb-and-c-amps-out).
- On a 2023 Bronco all front and rear USB ports share one 10 A fuse
  (https://bronco6g.com/forum/threads/usb-ports-max-rating.97386/).
- Car USB-C ports are generally not USB-PD (https://www.kbb.com/car-advice/vehicles-with-usb-c-chargers/).

**The Bronco SYNC 4 data port's real current limit and over-current behaviour are UNCONFIRMED.**
First task on the vehicle: put an inline USB power meter and a load on the data port and record
(a) voltage at 0.5 / 1.0 / 1.5 / 2.0 A, (b) the current at which the port shuts off, (c) whether it
recovers by itself.

### 2.3 What the Pi 5 draws

| Condition | Power | Current at 5 V | Source |
|---|---|---|---|
| Idle, with Active Cooler | 3.1 W | 0.62 A | REPORTED as an official figure: https://www.raspberrypi.com/news/reducing-raspberry-pis-carbon-footprint-with-the-right-low-power-modes/ |
| Idle, 8 GB board (C1 stepping) | 3.2 W | 0.64 A | https://www.jeffgeerling.com/blog/2024/new-2gb-pi-5-has-33-smaller-die-30-idle-power-savings/ |
| Idle, headless, Wi-Fi only | ~3.0 W | 0.6 A | https://raspberry.tips/en/raspberrypi-tutorials/raspberry-pi-power-consumption-update-2026-all-models-compared |
| All four cores loaded (stress-ng), 8 GB | 9.8 W | 1.96 A | Geerling, same post |
| Heaviest CPU load, with Active Cooler | 10.1 W | 2.0 A | Raspberry Pi news post above |
| Shut down, default EEPROM | 1.39 W | 0.28 A | https://www.jeffgeerling.com/blog/2023/reducing-raspberry-pi-5s-power-consumption-140x/ |
| Shut down, `POWER_OFF_ON_HALT=1` | 0.12 W | 0.02 A | same |

Estimate for this project's steady state (UNCONFIRMED, derived): one core mostly busy with the
encoder (section 3), roughly half a core for compositor + capture + colour conversion, a browser or
native UI redrawing at 30 fps on the GPU, Wi-Fi receiving a video stream, Bluetooth idle or in a
call. That is 1.5-2.5 loaded cores: **about 5.5-7.5 W, 1.1-1.5 A**, with short peaks towards 2 A
during boot, app launch and page loads.

Consequences:

- A plain 0.5 A port **cannot run a Pi 5 at all** (idle alone exceeds it). Expect a boot loop or the
  car disabling the port.
- A 1.5 A port is marginal: steady state fits only with the caps in 2.4; peaks do not.
- 2.1 A or more is workable.
- Raspberry Pi engineers said in issue 77 that 3 A at 5 V is marginal for a Pi 5 and that 1.5 A
  "would not work" (as a general statement, without the mitigations below).
- `orangecar` states flatly "The car's USB port is not enough" and "Do not power the board from the
  car's CarPlay port" for its (hungrier, NVMe-equipped) board (`orangecar/docs/hardware.md` lines 27
  and 150), and traces most of its hard failures to 5 V sag.

### 2.4 Mitigations (configuration the project must ship)

`config.txt`:

```
arm_freq=1500              # cap CPU clock (stock is 2400); UNCONFIRMED saving, see below
camera_auto_detect=0
display_auto_detect=0
dtoverlay=vc4-kms-v3d,nohdmi   # keep the V3D GPU, drop both HDMI outputs
dtparam=audio=off
force_eeprom_read=0
disable_poe_fan=1
# usb_max_current_enable stays unset (0)
```

- `nohdmi` is a documented parameter of the `vc4-kms-v3d` overlay ("Disable both HDMI 0 & 1
  outputs"; `overlays/README`, `rpi-6.18.y`). The V3D render node used for headless rendering is a
  separate DRM device and is expected to remain (UNCONFIRMED until tested). Power saved with no
  monitor attached is probably small.
- `arm_freq` underclocking is supported (https://www.jeffgeerling.com/blog/2023/overclocking-and-underclocking-raspberry-pi-5/);
  idle power does not change because the governor already scales down, load power does. The exact
  saving at 1500 MHz is UNCONFIRMED; measure with `vcgencmd pmic_read_adc`. Encoder cost in section 3
  scales inversely with clock, so 1500 MHz makes the encoder about 1.6 times more expensive in
  core-percent - still within budget at 1920x720.
- An alternative with the same effect at runtime: write a maximum to
  `/sys/devices/system/cpu/cpufreq/policy0/scaling_max_freq` and/or take cores offline
  (`/sys/devices/system/cpu/cpu3/online`). Capping to three cores bounds the worst-case peak.

Bootloader EEPROM (`rpi-eeprom-config --edit`):

```
PSU_MAX_CURRENT=3000       # skip PD negotiation; do NOT claim 5000
POWER_OFF_ON_HALT=1
BOOT_UART=0
NET_INSTALL_AT_POWER_ON=0
BOOT_ORDER=0xf1            # SD only, then retry
```

`PSU_MAX_CURRENT=3000` also removes the PD negotiation timeout from every boot with a non-PD source
(section 5.1).

Runtime rules for the program:

- Unused radios and devices off: `ip link set eth0 down`; no USB-A peripherals; no NVMe HAT
  (an SSD adds watts and `orangecar` saw its NVMe drop off the bus on every 5 V sag).
- Start heavy things one at a time during boot (gadget first, then compositor, then UI, then
  browser). `orangecar` had to CPU-cap `systemd-udevd` because simultaneous driver probing about 6 s
  into boot browned out its board (`orangecar/docs/hardware.md` lines 96, 109).
- Never run `apt`, compilers or other bursty jobs on car power.
- Monitor supply health once per second and log it:
  - `vcgencmd get_throttled` bit field (REPORTED, long-standing firmware interface): bit 0
    under-voltage now, bit 1 frequency capped now, bit 2 throttled now, bit 3 soft temperature limit;
    bits 16-19 the same four conditions "has occurred since boot".
  - `vcgencmd pmic_read_adc` prints per-rail values; `EXT5V_V` is the input voltage
    (https://learn.arm.com/learning-paths/cross-platform/rpi5-energy-per-token/read-the-pmic/). There
    is no input-current reading.
  - The under-voltage threshold on earlier models is 4.63 V; the Pi 5 value is UNCONFIRMED.
  - On under-voltage: drop encoder frame rate/bitrate, lower `scaling_max_freq`, pause video decode.
- Cooling: a sealed Pi 5 in a hot cabin will thermally throttle (firmware throttles from about 80 C;
  UNCONFIRMED exact figures). A passive heatsink case is preferred over the Active Cooler, whose fan
  draws from the same current budget as the USB peripherals
  (https://www.raspberrypi.com/documentation/computers/raspberry-pi.html).

### 2.5 Contingency if the port cannot supply enough

If measurement (2.2) shows less than about 1.5 A sustained, the single-cable goal cannot be met with
software alone. The hardware fallback is a **USB-C power/data splitter**: D+/D- (and CC) go to the
car's data port, VBUS comes from a 12 V -> 5 V / 5 A automotive converter. Requirements: the car's
VBUS must not be connected to the converter's output (no back-feeding the head unit), and the
converter should be on an ignition-switched circuit. Raspberry Pi's blog recommends the same idea
("powers the device externally while passing only data") for laptops. The user's stated intent is a
single cable; treat this as a fallback to offer, not the default design.

### 2.6 Engine start, start-stop and ignition-off

- During cranking the 12 V rail dips for a few hundred milliseconds; the head unit may reset its USB
  hub or drop VBUS. Whether the Bronco's port holds 5 V through a crank, or through an auto
  start-stop restart, is UNCONFIRMED. Log `EXT5V_V` and `get_throttled` across several starts.
- Design assumption: **power can vanish at any instant, including during boot**, and may return
  within a second. Nothing may depend on a clean shutdown (section 5).
- After ignition-off, cars commonly keep USB ports alive for minutes, then cut them. The program
  will see the USB bus go to `suspended`/`not attached` first. On that event it should stop the
  encoder and UI and idle; it must **not** `poweroff`. With `POWER_OFF_ON_HALT=1` a halted Pi 5
  stays off until the power button is pressed or power is removed and re-applied
  (https://www.raspberrypi.com/documentation/computers/raspberry-pi.html, bootloader options), so a
  Pi that halted while the port stayed live would be dead at the next engine start.
- Leave `WAIT_FOR_POWER_BUTTON` at 0 so the board boots whenever power appears (same page). Auto-boot
  after power loss is REPORTED working (Home Assistant forum thread on the Pi 5 power button).
- Idle draw of about 3 W for the minutes the port stays live after ignition-off is the car's concern
  only if the port stays powered indefinitely; verify the port really turns off.

---

## 3. H.264 encoding

### 3.1 No hardware encoder

CONFIRMED: "Raspberry Pi 5 does not feature a hardware H.264 encoder, relying instead on the libx264
software encoder running on its 2.4GHz quad-core Arm Cortex-A76 processor"; "there are no hardware
H.264 encoders on the BCM2712 chip". Raspberry Pi white paper "H.264 encoding performance on
Raspberry Pi 5-series computers" (RP-010033-WP-1, 28 April 2026):
https://pip-assets.raspberrypi.com/categories/685-app-notes-guides-whitepapers/documents/RP-010033-WP-1-H.264%20encoding%20performance%20on%20Raspberry%20Pi%205_series%20computers.pdf

The only video hardware block is an HEVC *decoder* (`hevc_dec: codec@800000` in `bcm2712-ds.dtsi`).
H.264 *decoding* (for example YouTube) is also software on the Pi 5.

### 3.2 Official measurements (1920x1080, 30 fps, Pi 5 8 GB, Trixie)

Method: ffmpeg + libx264, 560-frame camera clip, CPU time (user+system, all threads) normalised to
"percent of one core needed to sustain 30 fps". Stated measurement noise 10-20 %.

Two configurations, taken from `rpicam-vid`:

| | Low latency | High quality |
|---|---|---|
| x264 preset / tune | `ultrafast` / `zerolatency` | `superfast` / none |
| B-frames | 0 | 1 |
| CABAC, deblocking, 8x8 DCT | off | on |
| Extra params (both) | `refs=1 weightp=0 weightb=0 me=dia scenecut=0 rc-lookahead=0 mixed-refs=0 merange=16 subme=0` | same, plus `partitions=i8x8,i4x4` |
| Threading in rpicam-apps | slice threads, auto thread count | frame threads, auto thread count |

(Threading rows from `encoder/libav_encoder.cpp` in https://github.com/raspberrypi/rpicam-apps.)

| Target bitrate | Low latency: CPU, PSNR | High quality: CPU, PSNR |
|---|---|---|
| 1 Mbit/s (968 kb/s) | 64.8 %, 39.08 dB | 106.6 %, 41.81 dB |
| 2 Mbit/s (2064) | 66.9 %, 42.02 dB | 112.5 %, 44.21 dB |
| 3 Mbit/s (3014) | 68.7 %, 43.50 dB | 117.2 %, 45.22 dB |
| 4.4 Mbit/s (4401) | 70.6 %, 44.81 dB | 122.9 %, 46.16 dB |
| 6.4 Mbit/s (6426) | 74.4 %, 46.10 dB | 128.4 %, 47.03 dB |
| 9.4 Mbit/s (9382) | 78.0 %, 47.29 dB | 135.3 %, 47.82 dB |
| 20 Mbit/s | 89.5 %, 49.44 dB | 152.7 %, 49.27 dB |

Bitrate tracking of both presets is within 2-3 % of target. The paper does not measure latency.

Independent data point: `orangecar` measured 0.5-0.8 of one Cortex-A76 core for 1200x512 at 25 fps
with libx264 `superfast`, GOP 15, 3000 kbit/s, and about 0.9 core for the whole pipeline
(browser + compositor + capture + encode) on a static page
(`orangecar/docs/hardware.md` lines 82-84; `orangecar/docs/architecture.md` lines 149, 177). That is
noticeably more than linear scaling from the white paper's high-quality row would predict, so treat
the estimates below as optimistic.

### 3.3 Estimates for the resolutions of interest (UNCONFIRMED, linear pixel scaling)

Low-latency preset, 30 fps, 2-5 Mbit/s, stock 2400 MHz clock. Screen content (flat UI, little
motion) is cheaper than camera footage; map scrolling and video playback are not.

| Resolution | Pixels vs 1080p | CPU (one core = 100 %) | Encode time per frame, single thread |
|---|---|---|---|
| 800x480 | 0.19 | 12-17 % | about 1.5-2 ms |
| 1280x720 | 0.44 | 28-35 % | about 3-4 ms |
| 1920x720 | 0.67 | 42-52 % | about 5-6 ms |
| 1920x1080 | 1.00 | 62-78 % (measured) | about 7-9 ms |

Latency reasoning: with `tune=zerolatency` x264 has no lookahead and no frame delay; every input
frame produces its output inside the same call. So encoder latency equals encode time, a few
milliseconds. End-to-end added latency on the Pi is dominated by frame pacing (up to one 33 ms frame
interval between render and capture) rather than by the encoder.

### 3.4 Encoder requirements for the implementers

- Input must be 8-bit YUV 4:2:0 (I420 or NV12). Captured frames arrive as 32-bit XRGB/ARGB
  (section 4.3) and must be converted by the program. Do **not** hand BGRA to libx264 directly:
  x264 treats an RGB colourspace as a request to encode RGB/4:4:4, which car decoders will not play.
  Conversion of 1920x720 with NEON code is about 1 ms (UNCONFIRMED).
- Start from: `preset=ultrafast` or `superfast`, `tune=zerolatency`, no B-frames, `rc-lookahead=0`,
  `scenecut=0`, VBV-constrained bitrate (`vbv-maxrate` = target, `vbv-bufsize` about one second or
  less), fixed keyframe interval, ability to force an IDR on request. Profile/level, SPS/PPS framing
  (Annex-B vs length-prefixed), keyframe interval and resolution are dictated by the CarPlay stream
  spec, not by this document.
- Threading choice has a compatibility side effect: slice threads produce several slices per frame.
  If a head unit's decoder mishandles multi-slice pictures, use one thread and one slice - the table
  above shows a single core is enough at every target resolution.
- Give the encoder its own thread, pinned to one core (`sched_setaffinity`), so that UI and browser
  load cannot starve it.

### 3.5 Options from Rust

| Option | How | Pros | Cons |
|---|---|---|---|
| libx264 via FFI | `x264-sys` / `x264` crates or own `bindgen` against `libx264-dev` | Best quality per CPU; all knobs; lowest latency; in-process | libx264 is GPL-2.0-or-later: linking makes the combined program GPL. Crate maintenance state UNCONFIRMED. |
| ffmpeg child process | spawn `ffmpeg -f rawvideo ... -c:v libx264 ... -f h264 -`, raw frames on stdin, Annex-B on stdout | No linking (licence isolation); trivial to tune; proven by `orangecar` (`docs/architecture.md` lines 149, 165) | Extra pipe copies (about 2 MB per 1920x720 I420 frame), process supervision, forcing an IDR on demand is awkward. Trixie ffmpeg is 7.1.6 (`8:7.1.6-0+deb13u1+rpt1`). |
| OpenH264 | `openh264` crate (builds Cisco's source; `catplay` uses 0.9.3 for *decoding*, `catplay/c2a/catplay_decoder/Cargo.toml` line 8) | BSD licence; pure in-process; simple API | Constrained Baseline only; encoder speed on A76 UNCONFIRMED (expected slower than x264 ultrafast at equal quality); fewer rate-control knobs |
| GStreamer | `gstreamer` + `gstreamer-app` crates; `appsrc ! videoconvert ! x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! appsink` | Colour conversion and parsing included; PipeWire integration | Large dependency; `x264enc` lives in gst-plugins-ugly; more latency traps (queues) |

Recommendation: start with the ffmpeg child process (fastest to a first picture, no licence
entanglement), keep the encoder behind a trait, and move to in-process libx264 only if IDR-on-demand
or latency requires it. Keep OpenH264 as the permissive-licence fallback (`orangecar` also lists
libopenh264 as its fallback).

---

## 4. Headless rendering, capture and touch injection

### 4.1 What Trixie provides (CONFIRMED from the Raspberry Pi Trixie package index, 2026-12-23)

| Package | Version |
|---|---|
| `labwc` (the default Raspberry Pi OS compositor) | 0.20.2 |
| `libwlroots-0.20` (also 0.19 and 0.18 co-installable) | 0.20.2 |
| `cage` (single-application kiosk compositor) | 0.3.1 |
| `wayvnc` | 0.10.2 |
| `pipewire` | 1.4.2 |
| `bluez` | 5.82 |

labwc's source registers, among others: `wlr_screencopy_manager_v1`,
`ext_image_copy_capture_manager_v1` with `ext_output_image_capture_source_manager_v1`,
`wlr_export_dmabuf_manager_v1`, `zwp_linux_dmabuf_v1`, virtual keyboard and virtual pointer, and it
always creates a wlroots headless backend so that virtual outputs can be added
(`src/server.c`, `src/seat.c` in https://github.com/labwc/labwc, master). Whether the 0.20.2 build in
Trixie matches master on every protocol is UNCONFIRMED; enumerate globals at start-up and fall back.

### 4.2 Running a compositor with no display

wlroots environment variables (`docs/env_vars.md` in https://gitlab.freedesktop.org/wlroots/wlroots;
the current file could not be fetched, so `WLR_BACKENDS`, `WLR_HEADLESS_OUTPUTS`,
`WLR_LIBINPUT_NO_DEVICES` and `WLR_RENDERER` are CONFIRMED from an older mirror of that file and
`WLR_RENDER_DRM_DEVICE` is REPORTED from wlroots commit notes):

| Variable | Value | Effect |
|---|---|---|
| `WLR_BACKENDS` | `headless,libinput` | No DRM/KMS output; one virtual output; real input devices (needed for uinput touch) |
| `WLR_HEADLESS_OUTPUTS` | `1` | Number of virtual outputs |
| `WLR_LIBINPUT_NO_DEVICES` | `1` | Do not abort when no input device exists yet |
| `WLR_RENDERER` | `gles2` | Force the GPU renderer (`pixman` = software, avoid) |
| `WLR_RENDER_DRM_DEVICE` | `/dev/dri/renderD128` (verify) | Which render node the headless backend uses; needed because no DRM backend picks one |
| `XDG_RUNTIME_DIR` | private directory, mode 0700 | Wayland socket location |

- The headless output is named `HEADLESS-1` and defaults to 1280x720. Set the car's resolution and
  30 Hz with the `wlr-output-management` protocol (for example the `wlr-randr` tool:
  `--output HEADLESS-1 --custom-mode 1920x720@30`). Custom-mode support on headless outputs is
  REPORTED by `orangecar` (cage, 1200x512 at 25 Hz, `docs/architecture.md` lines 147-155).
- The `libinput` backend needs access to `/dev/input/*` through a seat (seatd or logind) or root.
  `orangecar` runs cage as root in a private runtime dir. Running as a dedicated user in groups
  `video`, `render`, `input` with `seatd` is cleaner; UNCONFIRMED which is less trouble on Trixie.
- On the Pi 5 the GPU is V3D 7.1 with Mesa; the render node number is not guaranteed
  (`renderD128` vs `renderD129`). Resolve it by scanning `/sys/class/drm/renderD*/device/driver` for
  `v3d`.
- GPU-accelerated headless wlroots on the Pi 5 specifically: no published measurement found.
  UNCONFIRMED but expected to work (same code path as any render-node-only setup; `orangecar` does
  it on a Mali GPU).

Compositor choice:

| Compositor | Fit |
|---|---|
| **cage** | One fullscreen client. Right if the whole UI (launcher, navigation, media) is a single application or a single browser window. Smallest moving part; used by `orangecar`. |
| **labwc** | Several windows/apps with switching. Already installed; touch-to-output mapping is configurable (`<touch deviceName=... mapToOutput=.../>` in `rc.xml`; `src/seat.c`). Right if Spotify/YouTube/navigation run as separate processes. |
| sway | Works headless too, but not installed by default and brings tiling semantics nobody needs. |
| weston | Has its own headless backend and its own capture path (not wlr protocols); would need different client code. Not recommended. |
| No compositor | The Rust UI renders offscreen itself (EGL on the render node, or wgpu) and hands frames straight to the encoder. Lowest latency and fewest parts, but cannot show a browser. Viable only if every app is native. |

Recommendation: cage if the UI is one shell application embedding everything, otherwise labwc. Keep
the capture/input code compositor-agnostic (plain wlroots protocols), so the choice can change.

### 4.3 Frame capture

| Method | Mechanism | Verdict |
|---|---|---|
| `wlr-screencopy-unstable-v1` | Client asks for the next frame of an output, receives buffer parameters, supplies a `wl_shm` or DMA-BUF buffer, compositor copies into it | **Primary.** Present in every wlroots compositor; `copy_with_damage` blocks until something changed, so a static screen costs nothing. Used by `orangecar` (`carplay/src/stream/wlcapture.rs` per `docs/architecture.md` line 159). |
| `ext-image-copy-capture-v1` | Standardised successor (wlroots 0.19+): persistent capture session, explicit damage, cursor sessions | **Secondary / future.** Implement when present; screencopy is the legacy path upstream (https://www.phoronix.com/news/Wayland-Merges-Screen-Capture). |
| `wlr-export-dmabuf` | Hands out the compositor's own scan-out buffer | Avoid; less control, deprecated in practice. |
| PipeWire screencast via xdg-desktop-portal-wlr | Portal session -> PipeWire stream | Avoid: extra daemons, permission dialogs, more latency, nothing gained headless. |

Screencopy sequence the client must implement (protocol facts, wlr-protocols):

1. Bind `zwlr_screencopy_manager_v1`, the `wl_output` for `HEADLESS-1`, `wl_shm`
   (and `zwp_linux_dmabuf_v1` if using DMA-BUF).
2. `capture_output(overlay_cursor = 0, output)` -> a frame object.
3. Events on the frame: `buffer(format, width, height, stride)` (shm option),
   `linux_dmabuf(format, width, height)` (version 3), then `buffer_done` (version 3).
4. Attach a matching buffer; request `copy` (immediately) or `copy_with_damage` (wait for damage).
5. Events: `flags` (bit 0 = image is Y-inverted), optional `damage` rectangles, then
   `ready(tv_sec_hi, tv_sec_lo, tv_nsec)` with the presentation timestamp - or `failed`.
6. Destroy the frame object and repeat. Request the next frame before processing the current one
   (two buffers, ping-pong) to avoid losing a frame interval.

Buffer type:

- **`wl_shm` first.** Always works. The compositor reads the GPU frame back into shared memory;
  for 1920x720 XRGB that is 5.5 MB per frame, about 166 MB/s at 30 fps. Read-back cost on V3D is
  UNCONFIRMED (expected a few milliseconds).
- **DMA-BUF as an optimisation.** `orangecar` copies into a *linear* DMA-BUF allocated from
  `/dev/dma_heap/system` so the compositor does a GPU blit and the client can read normal cached
  memory (`docs/architecture.md` lines 148, 161). Whether V3D can render into a system-heap buffer is
  UNCONFIRMED. Do not mmap GPU-allocated buffers and read them byte-wise; that can be very slow.

Pacing: with a 30 Hz headless output and `copy_with_damage`, frames arrive at most every 33 ms and
not at all while the screen is static. The stream layer must be told when to repeat the last frame
or send nothing (CarPlay stream spec decides).

Rust crates: `wayland-client` + `wayland-protocols-wlr` (screencopy, virtual pointer, output
management) + `wayland-protocols` (linux-dmabuf, ext-image-copy-capture under its staging feature).
Existing Rust capture programs to read for behaviour, not to copy: `wl-screenrec`, `libwayshot`.
Crate versions/licences UNCONFIRMED.

### 4.4 Touch injection

| Method | Multi-touch | Notes |
|---|---|---|
| **`uinput` virtual touchscreen** | Yes | **Primary.** Kernel module `uinput` (`CONFIG_INPUT_UINPUT=m`; `modprobe uinput`, access to `/dev/uinput`). Proven by `orangecar` (`docs/architecture.md` lines 191-193). |
| `wlr-virtual-pointer-unstable-v1` | No (pointer only) | Fallback for single-finger taps and drags; supports absolute motion (`motion_absolute(time, x, y, x_extent, y_extent)`), buttons, axis. No libinput/seat needed. Apps see mouse events, so touch scrolling/pinch gestures will not behave like touch. |
| libei | - | Not offered by wlroots compositors. Not applicable. |
| A wlroots virtual *touch* protocol | - | Does not exist. |

uinput device contract:

- Properties: `INPUT_PROP_DIRECT` (marks it a touchscreen, not a touchpad).
- Key bits: `BTN_TOUCH`.
- Absolute axes, multi-touch protocol type B: `ABS_MT_SLOT` (0..N-1), `ABS_MT_TRACKING_ID`
  (-1 = lift), `ABS_MT_POSITION_X` and `ABS_MT_POSITION_Y` (range 0..width-1 / 0..height-1 of the
  stream, or the car's HID logical range 0..32767 as `orangecar` receives it, scaled), plus legacy
  `ABS_X`/`ABS_Y` mirrors of slot 0. Every report ends with `SYN_REPORT`.
- Give it a fixed name (for example "carlink-touch") so the compositor config can match it.
- The device must be mapped to the headless output; otherwise coordinates are scaled over the wrong
  area. labwc: `<touch deviceName="carlink-touch" mapToOutput="HEADLESS-1"/>`. cage with one output
  maps it implicitly (REPORTED by `orangecar`).
- Create the device **before** starting the compositor, or rely on libinput hot-plug (works, but
  the device appears through udev and can be delayed when udev is busy at boot - `orangecar` saw
  10-45 s with a CPU-capped udev, `docs/architecture.md` line 260).

Rust: the `evdev` crate (has a uinput virtual-device builder) or `input-linux`. UNCONFIRMED versions.

Hardware keys/knobs from the car (if any) can use the same uinput device with `EV_KEY` codes, or
`virtual-keyboard-unstable-v1`.

### 4.5 Application-platform caveats

- The Pi 5 kernel (`kernel_2712.img`) uses **16 KiB pages**. Most software is fine; some prebuilt
  binaries are not. If a needed binary fails, `kernel=kernel8.img` in config.txt selects the 4 KiB
  kernel. Whether Chromium's Widevine DRM component (needed by the Spotify web player and some
  YouTube content) works on Pi OS Trixie arm64 is UNCONFIRMED; a native Spotify Connect client
  avoids the question.
- YouTube playback is software-decoded H.264/VP9/AV1 on top of software H.264 encoding; at 720p
  this roughly doubles CPU load and power. Prefer 720p or lower streams.
- Audio: the Pi 5 has no analogue output. App audio must be captured from a PipeWire/Pulse null-sink
  monitor and sent over the CarPlay link (`orangecar/docs/hardware.md` line 300 does this with
  PulseAudio).

---

## 5. Boot time and surviving abrupt power loss

### 5.1 Boot time

Source: Raspberry Pi white paper "Optimising boot time on Raspberry Pi single-board computers"
(RP-010196-WP-1, June 2026):
https://pip-assets.raspberrypi.com/categories/685-app-notes-guides-whitepapers/documents/RP-010196-WP-1-Optimising%20boot%20time%20on%20Raspberry%20Pi%20single-board%20computers.pdf

- A Pi 5-generation board reaches "Starting OS" (kernel hand-off) in **about 7 seconds with default
  settings**; "large gains (measured in seconds) are not achievable" in the firmware stage, though
  Pi 5 defaults (network install etc.) add avoidable time. RP1 initialisation is a blocking step
  that cannot be skipped. CONFIRMED.
- On a non-PD supply the bootloader waits for a USB-PD negotiation timeout; `PSU_MAX_CURRENT` skips
  it - "one of the larger single gains available at the EEPROM stage on Pi 5". CONFIRMED. This
  applies directly to a car port.
- Recommended EEPROM settings: `BOOT_ORDER` listing only the real boot device, `BOOT_UART=0`,
  `NET_INSTALL_ENABLED=0`, `NET_INSTALL_AT_POWER_ON=0`, `PSU_MAX_CURRENT`.
- Recommended config.txt: `camera_auto_detect=0`, `display_auto_detect=0`, `force_eeprom_read=0`,
  `disable_poe_fan=1`. `max_framebuffers=0` removes HDMI EDID probing but also the early
  framebuffer - acceptable here since there is no display.
- Kernel command line: add `quiet` (or `loglevel=3`); serial console output is slow, so remove
  `console=serial0,115200`.
- initramfs: shrink it or drop it (`auto_initramfs=0`) when root is a plain partition; use zstd if
  kept. Note the stock overlay-root feature (5.3) needs an initramfs.
- A read-only root (squashfs/EROFS) removes fsck and journal replay; "journal replay on ext4 after
  an unclean shutdown can add several seconds". With an ext4 root kept read-only, `fsck` can be
  skipped.
- Use `systemd-analyze critical-chain`, mask unneeded units, and do not gate anything on NTP.

Project-specific rules:

- Target: **gadget bound to the UDC within about 12-15 s of power-on** (UNCONFIRMED; 7 s firmware +
  kernel + early userspace). Measure with `BOOT_UART=1` during development.
- The CarPlay daemon is the first real service: a systemd unit with no dependency on network,
  Bluetooth, graphical target or time sync, ordered only after configfs and the UDC device exist.
  Compositor, UI, Wi-Fi and Bluetooth start in parallel or afterwards. The first video frame may be
  a static splash rendered without the compositor.
- Units to mask on the appliance image: `cloud-init*`, `NetworkManager-wait-online`, `apt-daily*`,
  `man-db.timer`, `ModemManager`, `triggerhappy`, `rpi-connect*`, the desktop session
  (`lightdm`), `cups*`, swap (`dphys-swapfile`/`rpi-swap`), `rpi-usb-gadget*`.
- `initial_turbo` / `force_turbo` are unnecessary on Pi 5: early boot code already runs at maximum
  safe clocks (white paper, "Clocks").

### 5.2 Storage choice

- microSD of Application Performance Class A2 (the Pi 5 supports SD command queueing) or industrial
  /high-endurance grade. NVMe is faster but costs power and, per `orangecar`, drops off the bus when
  5 V sags. Recommendation: SD card, read-only.

### 5.3 Read-only root

Stock mechanism (CONFIRMED from the `raspi-config` source, Trixie branch,
https://github.com/RPi-Distro/raspi-config): "Performance Options -> Overlay File System" installs
the `overlayroot` package and prepends `overlayroot=tmpfs ` to `cmdline.txt`; it offers a separate
switch to mount the boot partition read-only. Non-interactive: `raspi-config nonint enable_overlayfs`
and `enable_bootro` (function names from the script; argument conventions UNCONFIRMED). All writes
then go to RAM and vanish at power-off; the SD card is never written, so a power cut cannot corrupt
it. On Bookworm it was reported that every mounted partition except /boot becomes read-only overlay,
with no documented way to exclude a data partition (REPORTED, a user report surfaced by web search;
the original thread was not read, so treat as UNCONFIRMED for Trixie).

Recommended layout for this appliance:

| Partition | Filesystem | Mount | Notes |
|---|---|---|---|
| p1 boot | FAT32 | `/boot/firmware`, read-only | Firmware, kernel, overlays, config.txt |
| p2 root | ext4 (or EROFS/squashfs later) | `/`, read-only, tmpfs overlay | The whole OS and the program |
| p3 data | ext4, `noatime,commit=5`, or f2fs | `/data`, read-write | Settings, Wi-Fi credentials, Bluetooth pairing keys, caches worth keeping |

Rules:

- Everything that must persist lives on `/data` and is written with write-temp-file, `fsync`,
  `rename`, `fsync` of the directory (the pattern `orangecar` uses, `docs/hardware.md` lines 117-120).
- Bluetooth link keys: BlueZ stores them under `/var/lib/bluetooth`; bind-mount that directory from
  `/data`, or the iPhone pairing is lost at every power cycle.
- NetworkManager connections (`/etc/NetworkManager/system-connections`) likewise.
- The Pi 5 has an RTC but no backup battery unless one is fitted to the J5 connector; after a power
  cut the clock is wrong until NTP succeeds, which breaks TLS for the first seconds online. Either
  fit the RTC battery (cheap, recommended) or persist `systemd-timesyncd`'s clock file on `/data`.
- `/data` will occasionally see an unclean unmount; ext4 journal replay handles it. Keep the
  partition small so replay/fsck is fast, and tolerate a missing or corrupt settings file by falling
  back to defaults.
- Browser profiles/caches go to tmpfs (RAM is plentiful at 8 GB) unless login persistence is needed.

### 5.4 Updates

With a read-only root, updates are a deliberate maintenance action at home (remount rw or disable
the overlay, update, re-enable). Pin the kernel package (`apt-mark hold linux-image-rpi-2712`) if an
out-of-tree module (section 1.6) or the custom overlay is in use, and re-test after each kernel bump.

---

## 6. Bluetooth and Wi-Fi on the onboard radio

### 6.1 Hardware

- One combo chip: Infineon/Cypress CYW43455 - dual-band 802.11ac Wi-Fi (SDIO, driver `brcmfmac`,
  firmware file family `brcmfmac43455-sdio`) and Bluetooth 5.0 + BLE (UART, `hci_uart` with the
  Broadcom protocol; `CONFIG_BT_HCIUART_BCM=y`). Wi-Fi on SDIO2 is CONFIRMED in
  `bcm2712-rpi-5-b.dts` ("SDIO2 drives the WLAN interface"); the chip identity is from general
  Raspberry Pi 5 documentation (REPORTED here).
- Both radios share one antenna. Bluetooth always uses 2.4 GHz.

### 6.2 Coexistence

- When Wi-Fi is also on 2.4 GHz the two radios time-share the antenna. Reports for this chip family
  describe choppy Bluetooth audio under Wi-Fi load and reduced Wi-Fi throughput during Bluetooth
  traffic (https://github.com/RPi-Distro/firmware-nonfree/issues/33).
- Raspberry Pi tunes this through coexistence parameters in the Wi-Fi NVRAM text file. The Pi 5's
  `brcmfmac43455-sdio.txt` is reported to contain `btc_mode=1`, `btc_params8=0x4e20`,
  `btc_params1=0x7530`, `btc_params50=0x972c` (same issue). The Raspberry Pi engineer's summary:
  the tweak improves audio "at the cost of a large reduction in throughput" during Bluetooth
  activity. Users report both improvements and regressions from changing these lines, so leave the
  shipped values unless testing proves otherwise.
- **Put the Starlink link on 5 GHz.** Then Wi-Fi and Bluetooth do not share spectrum and only share
  the antenna front-end; this is the standard remedy. In NetworkManager set the connection's
  `802-11-wireless.band` to `a` (and optionally pin the BSSID). The Starlink router must have 5 GHz
  enabled; if it uses a single combined SSID the band lock still works.
- 5 GHz needs a regulatory domain: set the Wi-Fi country (`raspi-config nonint do_wifi_country US`,
  which also unblocks rfkill; kernel parameter form `cfg80211.ieee80211_regdom=US`). Without it the
  radio may stay blocked or be limited to 2.4 GHz.
- Disable Wi-Fi power save for streaming latency (`wifi.powersave = 2` in a NetworkManager conf
  drop-in, or `iw dev wlan0 set power_save off`).
- During a call avoid Bluetooth inquiry/scanning and Wi-Fi scans (NetworkManager background scans
  cause audible gaps on shared-antenna chips; pinning the BSSID suppresses roaming scans).
- If Wi-Fi is not needed in some mode, do not disable it with `dtoverlay=disable-wifi`; that is a
  boot-time switch. Use rfkill at runtime.

### 6.3 Hands-free calls (HFP) on the onboard Bluetooth

- The Pi is the Hands-Free unit; the iPhone is the Audio Gateway. Call audio (SCO/eSCO) travels over
  the same UART as HCI data on the onboard chip.
- Narrowband (CVSD, 8 kHz) is expected to work. Wideband (mSBC, 16 kHz) over the onboard UART
  controller has a history of problems on Raspberry Pi boards; current status with BlueZ 5.82 /
  PipeWire 1.4.2 on Trixie is **UNCONFIRMED**. Test early with the real iPhone.
- Fallback: a USB Bluetooth dongle (for example a Realtek RTL8761B-based one, which
  firmware-nonfree issue 33 and `orangecar/docs/hardware.md` line 30 both report working well) and
  `dtoverlay=disable-bt`. A dongle draws roughly 50-100 mA from the 600 mA USB-A budget and from the
  car's supply.
- Call audio then has to be bridged to the car through the CarPlay audio channels (speaker + car
  microphone); that routing belongs to the audio spec.

---

## 7. Reference configuration (summary)

`/boot/firmware/config.txt` additions:

```
[all]
dtoverlay=carlink-usb          # custom overlay, section 1.6 (bring-up: dtoverlay=dwc2,dr_mode=peripheral)
dtoverlay=vc4-kms-v3d,nohdmi
dtparam=audio=off
camera_auto_detect=0
display_auto_detect=0
force_eeprom_read=0
disable_poe_fan=1
arm_freq=1500                  # tune after power measurements
```

`/boot/firmware/cmdline.txt`: remove `console=serial0,115200`; add `quiet`; add
`cfg80211.ieee80211_regdom=US`; add `overlayroot=tmpfs` when the image is frozen.

Bootloader EEPROM: `PSU_MAX_CURRENT=3000`, `POWER_OFF_ON_HALT=1`, `BOOT_UART=0`,
`NET_INSTALL_AT_POWER_ON=0`, `BOOT_ORDER=0xf1`, `WAIT_FOR_POWER_BUTTON=0`.

Modules to load: `libcomposite`, `uinput` (and `cdc_ncm` on demand after the role switch).

Compositor environment: `WLR_BACKENDS=headless,libinput`, `WLR_HEADLESS_OUTPUTS=1`,
`WLR_LIBINPUT_NO_DEVICES=1`, `WLR_RENDERER=gles2`, `WLR_RENDER_DRM_DEVICE=<v3d render node>`.

---

## 8. Hardware test plan (ordered; each item retires an UNCONFIRMED)

1. Car port: voltage/current curve and over-current behaviour with a dummy load (section 2.2).
2. Bench: Pi 5 as FunctionFS + NCM gadget from a PC port through an inline meter; record current at
   idle, during boot, and with the full pipeline running (2.3).
3. Bench: custom overlay; role switch device -> host -> device via sysfs; VBUS not driven (1.6).
4. Bench: `EXT5V_V` and `get_throttled` under load from a current-limited 1.5 A supply (2.4).
5. Bench: headless cage/labwc on V3D at 1920x720@30, shm capture cost, dmabuf capture feasibility
   (4.2, 4.3).
6. Bench: x264 CPU percent and per-frame time at the car's resolution, at 2400 and 1500 MHz (3.3).
7. Bench: uinput multi-touch reaching a Chromium/GTK client on the headless output (4.4).
8. Bench: power-on to UDC-bound time; then 50 random power cuts with the read-only image (5).
9. Car: 5 V behaviour during cranking, start-stop restarts, and after ignition-off (2.6).
10. Car + iPhone: HFP call quality with Wi-Fi on 5 GHz streaming video; mSBC vs CVSD (6.3).

---

## 9. Consolidated UNCONFIRMED list

| # | Item | Section |
|---|---|---|
| U1 | Bronco SYNC 4 data port current limit, over-current and cranking behaviour | 2.2, 2.6 |
| U2 | Runtime USB role switch on Pi 5 DWC2 via `usb-role-switch` overlay; VBUS not sourced in host mode | 1.6 |
| U3 | Real power draw of the full pipeline (estimate 5.5-7.5 W) and saving from `arm_freq=1500` | 2.3, 2.4 |
| U4 | Pi 5 under-voltage threshold and thermal throttle points | 2.4 |
| U5 | UDC device name on current kernels (`1000480000.usb` expected) | 1.5 |
| U6 | BCM2712 DWC2 endpoint/FIFO totals identical to BCM283x | 1.5 |
| U7 | x264 cost at 800x480-1920x720 (linear estimates; `orangecar` suggests higher) and OpenH264 encoder speed | 3.3, 3.5 |
| U8 | GPU-accelerated headless wlroots on V3D; shm read-back cost; DMA-BUF capture into system-heap buffers | 4.2, 4.3 |
| U9 | Exact protocol set of Trixie's labwc 0.20.2 vs master | 4.1 |
| U10 | Achievable power-on-to-gadget time (target 12-15 s) | 5.1 |
| U11 | `raspi-config nonint` overlay arguments; excluding a data partition from overlayroot on Trixie | 5.3 |
| U12 | HFP wideband (mSBC) on the onboard CYW43455 with BlueZ 5.82 / PipeWire 1.4.2 | 6.3 |
| U13 | Widevine/Chromium on the 16 KiB-page kernel | 4.5 |
| U14 | How to turn the stock `rpi-usb-gadget` feature off; licences/versions of suggested Rust crates | 1.3, 1.5, 3.5, 4 |
| U15 | Whether stock host `cdc_ncm` works against the Bronco or needs the kind of patch `orangecar` ships | 1.6 |
