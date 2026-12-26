# Installing FordPiLink on the Raspberry Pi

For a Raspberry Pi 5 (8 GB) with Raspberry Pi OS trixie, user `pi`, and SSH access.

**Status:** it runs on a Pi 5 with a simulated car (`carlinkd --simulate`). A CarPlay session in the
truck is not confirmed yet. What was and was not checked is listed under
[What has been tested](#what-has-been-tested).

## 1. Install

Do this at home on a proper 5 V / 5 A supply, with internet. Never build or run `apt` on the
truck's USB port: the load can pull the voltage down.

Copy the project to the Pi. In PowerShell on the PC, in the project folder (leave out your
`target` folder, it is large and useless there):

```powershell
tar --exclude=./target --exclude=./.git --exclude=./.cargo -cf $env:TEMP\fordpilink.tar .
scp $env:TEMP\fordpilink.tar pi@fordpilink.local:
```

On the Pi:

```sh
mkdir -p ~/FordPiLink && tar -xmf ~/fordpilink.tar -C ~/FordPiLink && cd ~/FordPiLink
sudo bash deploy/install.sh --dry-run     # shows what would change
sudo bash deploy/install.sh
sudo reboot                               # the installer never reboots by itself
sudo fordpilink status
```

Keep the `m` in `tar -xmf`: it gives the files the current time. With the times of the PC, cargo can
take a changed file for an old one, and the old program is installed again.

The first build is long. If it stops for lack of memory, use `--jobs 2`. Rust is installed for the
user `pi` from Debian's `rustup` package when there is no Rust 1.90 or newer.

After the reboot `fordpilink status` must show a USB role knob ending in `-role-switch`. Without
it the Pi cannot do CarPlay; see [Problems](#problems).

You can run `install.sh` again at any time, for example after copying a new version. It replaces
only what changed. The old version keeps running until you reboot; `--start` restarts it at once.
In the truck use neither `--start` nor `systemctl restart carlinkd`: each time so far the truck cut the
power of the Pi then. Install, and let the next start of the truck do the rest.
`/etc/carlink/carlink.toml` and your keys are never overwritten.

## 2. Add the OpenAI key

```sh
sudo fordpilink key openai                # paste the key, it is not shown
```

No restart is needed: the assistant uses the key at the next press.

The key goes to `/etc/carlink/secrets/openai_api_key` (mode 0600, folder 0700). It is not on the
command line, in the shell history or in the logs. Never put it in `carlink.toml`.

Before you drive: make a separate OpenAI *project* for the car, create the key there, and set a
monthly limit on that project. The Pi's own daily limit (`assistant.daily_budget_usd`) is only an
estimate. If the Pi is lost or stolen, revoke the key: whoever has the SD card can read it.

Optional: `sudo fordpilink key google-places` and `sudo fordpilink key mapbox` give better
address search. Without them the free Photon service is used.

## 3. First in the truck: the power test

Do this before anything else. The truck may cut the USB power for a moment when the Pi changes
from "phone" to "host". If it does, a Pi powered only by that cable restarts, and one cable is not
enough. No keys, no iPhone and no Wi-Fi are needed.

1. Unplug the iPhone and any other phone from the truck.
2. On the Pi at home: `sudo fordpilink probe`, then `sudo poweroff`.
3. Park, engine on. Plug the Pi into the truck's **CarPlay data** port. Wait 3 minutes.
4. Bring the Pi back to its normal supply and look: `sudo fordpilink probe-log`
5. If the log shows the role-switch request (`ROLE SWITCH`), do it all again with
   `sudo fordpilink probe --switch`. This is the test that matters.
6. Back to normal: `sudo fordpilink normal`

| Log | Meaning |
|---|---|
| `window-complete`, lowest `ext5v` above 4.7 V | One cable is enough so far |
| A run that ends right after the `ack`, and the next start says so | The truck cut the power. You need hold-up hardware or a separate 5 V supply |
| `ext5v` below 4.7 V, or `throttled` not `0x0` | The port is too weak: try `--arm-freq 1500`, then a separate supply |
| No `ROLE SWITCH` line | The truck did not accept the Pi as a phone; keep the log, it says how far it got |

Probe mode allows 3 starts, so a truck that cuts the power cannot keep the Pi restarting for ever.
Every start uses one up, including the one at home in step 4.

With a separate 5 V supply the truck's own 5 V wire must **not** be connected to it: only data and
ground go to the truck. Then set `supply = "separate5v"` under `[usb.power]` in
`/etc/carlink/carlink.toml`.

The complete order of tests is section 10 of `docs/ARCHITECTURE.md`.

## 4. iPhone, Wi-Fi and Spotify

* **Calls:** first remove the iPhone's Bluetooth pairing with the truck (or switch it off), or two
  car kits fight over every call. Then pair from the FordPiLink screen, Settings. Turn on
  "Sync Contacts" for FordPiLink on the iPhone.
* **Contacts do not load:** Settings, iPhone tells how the last read ended. Unlock the iPhone, open
  Settings, Bluetooth and the (i) beside FordPiLink, and turn on "Sync Contacts". If there is no such
  switch, remove the pairing on both sides and pair again with this version running. If the phone turns
  the link down, disconnect it from the truck's own Bluetooth.
* **Phone audio:** what the iPhone plays comes out of the car, and it connects by itself when the car
  starts. Settings, Bluetooth has a switch for each, and one for Bluetooth itself.
* **Wi-Fi:** Settings, Wi-Fi on the car screen, or `sudo nmcli device wifi connect "NAME" --ask`.
  NetworkManager alone keeps the password. A network that cannot be joined is not kept, and the car
  goes back to the one before. When the router goes away and comes back, the car joins it again, for
  ever: it looks every 10 s in the first five minutes, and once a minute later. During a call it does
  not look and joins nothing by itself, because calls use the same antenna. The network last chosen on
  the screen goes first, then the strongest known one. While `carlinkd` runs, `nmcli device show wlan0`
  therefore says `GENERAL.AUTOCONNECT: no`; when it ends, NetworkManager chooses again. The switch in
  the settings is on again after the next start, because the Wi-Fi is the way into the Pi
  (`carlink-wifi-on.service`, which does not need `carlinkd`). Networks that
  ask for a user name, or show a page to sign in, do not work.
  Use a 5 GHz network: 2.4 GHz disturbs Bluetooth calls. To keep a network on 5 GHz:
  `sudo nmcli connection modify "NAME" wifi.band a`.
* **Send to car:** the address is `http://<name of the Pi>.local:8787`, normally
  `http://fordpilink.local:8787`. It is answered on Wi-Fi and, when the Pi is in your
  Tailscale network, at the same port of its Tailscale address. There your own devices pair with a
  button. A Pi with a Tailscale tag needs your Tailscale sign-in name in `http.tailscale_users`.
* **Setup page:** in Settings on the car screen, scan the QR code with the phone (same Wi-Fi). Keys
  can be added or replaced there, and it shows the state of the car.
* **Spotify:** with the phone on the same Wi-Fi, play something in the Spotify app and pick the car in
  its device list (needs Premium). That is all for listening. For search, playlists and likes from the
  car, add a client ID on the setup page and sign in there.

If the SD card was made with `wifi/prepare-sdcard.ps1`, your Wi-Fi passwords are still on its
boot partition. After the first good boot, delete the folder `/boot/firmware/fordpilink` (it can
also hold a Tailscale key) and the `write_files` part of `/boot/firmware/user-data`.

## 5. Waze and Google Maps (optional, experimental)

Android runs in a container (Waydroid). It is not known to work well on a Pi 5; everything else
works without it. Follow this order, with the screen session running:

```sh
sudo bash deploy/waydroid-setup.sh check
sudo bash deploy/waydroid-setup.sh kernel          # 4 KiB pages; then reboot and check again
sudo bash deploy/waydroid-setup.sh install         # adds the package source repo.waydro.id
sudo bash deploy/waydroid-setup.sh init gapps      # about 1 GB; Google's terms apply to you
sudo bash deploy/waydroid-setup.sh configure --density 200
```

Google Play has no tile of its own. Add this to `/etc/carlink/carlink.toml`, then run
`sudo systemctl restart carlinkd`. If the file already has `[apps.waydroid]`, add only the second
line there: the same heading twice makes the file invalid.

```toml
[apps.waydroid]
extra_apps = [["com.android.vending", "Google Play"]]
```

Open Google Play on the FordPiLink screen, wait a few minutes, and go on:

```sh
sudo bash deploy/waydroid-setup.sh certify         # shows an ID and what to do with it
sudo bash deploy/waydroid-setup.sh location        # the app that passes on the truck's position
```

While `location` runs, look at the FordPiLink screen: Google Play Protect may ask there whether the
app may be installed, also for an update, and the command waits for the answer.

After the steps that `certify` shows, sign in to Google Play and install Waze and Google Maps there.

Build the location app first (`android/location-helper/README.md`, section Build). The daemon does
the rest of the "Install" section there by itself. The same app lets the assistant operate Waze and
Google Maps (`[nav.control]`); the first test of that is in `crates/carlink-apps/README.md`.

Google Play refuses to work until *you* register that ID with your Google account at
`google.com/android/uncertified`; the script only prints the steps. If the Android window stays
black, run `configure --software-gl`: it works but is slow. `status` shows which GPU is in use.
Back to the normal kernel: `kernel-undo`.

Android draws a smaller picture and enlarges it: that makes the maps smoother, and everything keeps
its size. The driver chooses in Settings > Display > Map quality. "Automatic", the usual one, begins like
"Sharp" and draws a map less fine only when that map stays below 20 pictures a second; the page says where it is. "Balanced" draws exactly
`render_scale_pct` and `render_scale_wide_pct`; "Sharp" 10 and 5 more, "Smooth" 10 less. A choice that was made
by hand stays after an update. What "Automatic" does is in
`journalctl -u carlinkd | grep "map sharpness"`; what it has found is in `map_sharpness.json` in the data
directory, and choosing another quality and then "Automatic" again makes it begin anew. To
move all of them, set `render_scale_pct` (80) and, for the wide part of the car's screen,
`render_scale_wide_pct` (70) under `[apps.waydroid]`, 60 to 100, and restart the Pi. While an app is
open, a change between the two parts of the screen keeps the scale, because another one could end a
route ("Automatic" may change it during a route, and starts the route again if the app lost it). When Waze or Google Maps is in front and shows its map without a route, the scale of the new
part is taken after some seconds, and the app builds its screen once more.

When the screen session or Android itself breaks down, `carlinkd` starts Android again and opens the
app that was in front. Settings > Apps does it by hand, for one app or, with Spotify and YouTube, for all. A route that ran is lost with it: a card asks whether it goes on. After three tries without success it waits for a tap on an app. Follow it with
`journalctl -u carlinkd | grep -i android`.

`configure` also switches off Android's zoom effect when an app opens or closes. Movement inside the
apps, such as the map of Waze, stays as it is (`animator_duration_scale` is not touched). To get the
effect back, with an Android app open on the FordPiLink screen:

```sh
for s in window transition; do sudo waydroid shell -- settings put global ${s}_animation_scale 1; done
```

An Android that was set up earlier gets the change the same way with `0` instead of `1`, or by
running `configure` again with the same `--density` as before.

`configure` also switches off Android's opening film (`debug.sf.nobootanimation=1` in
`/var/lib/waydroid/waydroid.cfg`). Android plays it to the end before it says that it has started, and
does nothing else for about 8 s. An Android that was set up earlier keeps the film until `configure`
runs again, with the same `--density` as before. With `--boot-film` it comes back.

At each start of Android `carlinkd` switches off the banners of notifications and the small floating maps
(picture in picture) of Google Maps and Waze. The notifications still arrive, and other apps keep their
picture in picture. With `quiet_apps = false` under `[apps.waydroid]` and a restart of `carlinkd` both
are again as they were before `carlinkd` first changed them, also when you had switched them off
yourself. What you change in Android while `quiet_apps` is on is not kept.

Android starts dark and then follows the colours of the car screen: `carlinkd` tells it day or night
once that has lasted 5 s, and never while a route may run: when Waze or Google Maps has been open, it
waits until that app is in front with its plain map. Waze and Google Maps follow only when their
own setting for colours follows the system.

After the change to the 4 KiB kernel, repeat the USB role check of `fordpilink status`.

## Options

`sudo bash deploy/install.sh --help` lists everything. Values you choose are remembered.

| Option | Use |
|---|---|
| `--steps a,b` / `--skip a,b` | Run or leave out single steps |
| `--prebuilt DIR` | Install finished ARM programs instead of building |
| `--with gpsd` | USB GPS receiver, if the truck does not send its position |
| `--with eeprom` | Bootloader: no wait for a USB-PD supply at start, SD card only. Saves some seconds per start. Do the next boot on a good supply |
| `--arm-freq 1500` | Less power, slower. `off` undoes it |
| `--hdmi off` | Switches off HDMI. You then have SSH only |
| `--dock-width PX` | Space for the dock beside Waze and YouTube. 148 fits a screen 882 px high; use about 72 for 800x480. Set `dock_px` under `[apps.waydroid]` to the same number |

**OBD-II adapter:** an ELM327 on a common USB chip appears as `/dev/carlink-obd`. Set
`enabled = true` and `device = "/dev/carlink-obd"` under `[vehicle.obd]`. A USB GPS receiver with
one of the same chips (CH340, FTDI, CP210x, PL2303) gets that name too and is ignored by gpsd;
u-blox receivers with their own USB port are fine.

**Kernel network mode:** after setting `ncm = "kernel"` under `[usb]`, run
`install.sh --steps modules` and reboot. The step removes the block on `cdc_ncm`.

## What the installer changes

| Where | What |
|---|---|
| `/boot/firmware/config.txt`, `cmdline.txt` | A marked block with the USB overlay and faster start; `quiet`, no splash screen, no serial console. The originals stay beside them as `*.fordpilink-orig` |
| Fonts | `fonts-inter`, `fonts-dejavu-core`, and `fonts-noto-color-emoji`, without which emoji on web pages are empty boxes |
| Services | `carlinkd`, `carlink-compositor` (labwc without a display), `carlink-shell`, and `carlink-probe` (off) |
| User | `carlink`, without login; owns `/var/lib/carlink` and `/etc/carlink/secrets` |
| sudo | One rule: `carlink` may run `/usr/libexec/carlink-intent` as root (checked with `visudo`) |
| Computing time | System services and the services of the users go before Android when both want the processor (`CPUWeight=400` and `IOWeight=400` for `system.slice` and `user.slice`; the second only counts with the card scheduler `bfq`). Android starts 12 s after `carlinkd`, or at once when the car shows our picture. While it starts and the car does not show our picture yet, its own share is 25 in place of 100, for 60 s at most; `carlinkd` may give the sound and its picture encoder a higher priority (`LimitNICE=-11`). When memory runs out, the compositor and the shell are ended last (`OOMScoreAdjust=-500`) |
| Start-up | No desktop, no waiting for the network, no automatic `apt` runs, no cloud-init. The status report `fordpilink-diag` of the SD card setup is off, because it writes to the boot partition at every start |
| Network | NetworkManager keeps off the car link; `carlink-wifi-on.service` turns the Wi-Fi on at every start; Wi-Fi power saving off; once a minute it asks `network-test.debian.org` whether the internet is there; mDNS on `wlan0` and `eth0` only |
| polkit | One rule: `carlink` may look for Wi-Fi networks, start and stop known connections of any kind, and use the Wi-Fi switch (`/etc/polkit-1/rules.d/50-carlink-wifi.rules`). It may not change or read connections: `carlink-intent` saves a Wi-Fi network, removes one, and never gives out a password. `carlinkd` itself holds file rights near those of root (see `setcap` in `install.sh`), so this protects the passwords from the other programs of `carlink`, not from a broken `carlinkd` |
| Bluetooth, sound | Hands-free unit and loudspeaker for the phone; `carlinkd` passes both on to the car. The sound server of every other user (`/etc/wireplumber`) keeps off Bluetooth |
| Power cuts | Changed data is written to the card after 10 s instead of 30 s, and less of it waits in memory (`/etc/sysctl.d/90-carlink.conf`). `/var/lib/carlink-keep` (only root) holds good copies of the small files with sign-ins, keys and settings: Waze, every app that you install in Android, Android's accounts, the browser profiles, Bluetooth, Wi-Fi networks and FordPiLink's own. They are made in gear P and now and then on the road, never leave the Pi, and a file that a power cut has ruined comes back at the next start (`carlink-mend`, `carlink-mend-later`). See section 3.10 of `docs/ARCHITECTURE.md`, also for what this cannot do |
| Logs | Kept on the SD card (200 MB at most), so a drive that ends in a power cut can be read later |

**No automatic updates:** install them yourself at home now and then
(`sudo apt update && sudo apt full-upgrade`), then test the USB role knob again.

SSH and Tailscale are not touched.

### Privileges

`carlinkd` does not run as root, but it is close to it: it needs `cap_sys_admin`,
`cap_dac_override`, `cap_net_admin`, `cap_net_raw`, `cap_sys_time` and `cap_sys_rawio` for the USB
gadget, the network link, the clock and the USB port's registers (through `/dev/mem`: the kernel's
role switch alone does nothing while the car powers the port). They are attached to the program file, so the programs it starts, such
as Chromium and Waydroid, do not inherit them. Copying a new `carlinkd` by hand loses them; use the
installer.

This is not a wall against a hostile program: Chromium runs as the same user, so a break-out from
Chromium's own sandbox could read the keys, and could start `carlinkd` with settings of its own and
so get nearly root's rights. Keep Chromium up to date.

### Read-only system (not automatic)

A power cut can damage an SD card that is being written. FordPiLink writes its own files safely,
and Raspberry Pi OS offers a read-only mode (`raspi-config`, Performance, Overlay File System).
The installer never turns it on, because then **everything** is forgotten at power-off: Bluetooth
pairings, the Spotify sign-in, destinations, logs. Use it only after moving `/var/lib/carlink`,
`/etc/carlink`, `/var/lib/bluetooth` and `/etc/NetworkManager/system-connections` to a separate
writable partition.

## Problems

```sh
sudo fordpilink status      # services, USB, voltage, which keys are stored
sudo fordpilink boot        # how long the last start took, and what was slow
sudo fordpilink pair        # pair a phone without the truck's screen; it reconnects by itself later
sudo fordpilink logs        # live log
```

* **No USB role knob:** is `dtoverlay=carlink-dwc2` in `/boot/firmware/config.txt`? Then
  `sudo dmesg | grep -i dwc2`.
* **The Pi does not start after a boot change:** put the SD card in a PC and copy
  `config.txt.fordpilink-orig` over `config.txt`, and the same for `cmdline.txt`.
* **"Car cut USB power at the role switch":** see section 3. After changing the supply, delete
  `/var/lib/carlink/role_switch.marker`.
* **No sound in calls:** set `bluez5.enable-msbc = false` in
  `/var/lib/carlink/.config/wireplumber/wireplumber.conf.d/50-carlink.conf` and reboot. The next
  `install.sh` run puts the file back, so change `deploy/audio/` too.
* **Calls without sound after a system update:** BlueZ 5.86 and newer has a hands-free part of its own
  that competes with PipeWire for the calls. `install.sh` warns about it and changes nothing.
  `dpkg-query -W bluez` shows the version; trixie's own is 5.82. Do not take `bluez` from Debian
  testing.
* **No music from the phone:** after an update of these files reboot once, so that every sound server
  reads them. On the iPhone, choose FordPiLink in the list of loudspeakers.
* **No picture from the screen session:** `journalctl -u carlink-compositor`.

## What happens when something fails

| Failure | What follows |
| --- | --- |
| `carlinkd` crashes, or one of its main tasks is lost | the USB port is given back; systemd starts it again after 2 s, and after repeated crashes with growing waits of up to 20 s |
| `carlinkd` hangs | it stops its signs of life, systemd kills it (`WatchdogSec=30`) and starts it again |
| a panic in a task that can stand alone (assistant, vehicle data, sound capture, phone page) | only that task starts again |
| `carlink.toml` or a file below `/var/lib/carlink` is damaged | the broken parts get default values; the log names them and the screen says so for the settings. `carlinkd --check-config` stays strict |
| a power cut damages the map of Waze | the next start of Android finds it and removes it, and Waze loads its map again; its sign-in and settings files come back from a good copy when there is one (where Waze keeps those two is not confirmed). `journalctl -u carlinkd \| grep "files of Waze"`. Not every damage can be found: is the map gray and the log says `tiles=ok`, stop Waze, remove `tiles_nt.db*` in its folder `waze/maps` and open it. Has Waze lost its sign-in without a damaged file, the copies `user.db` and `user.old.db` are in `/var/lib/carlink-keep/com.waze`; with Waze stopped one of them can be put back with `sudo cp -p`, after `user.db-wal`, `-shm` and `-journal` of the live file are removed |
| the disk is full or read-only | everything runs, new settings last until the next start |
| Bluetooth, Avahi, PipeWire or WirePlumber crash | restarted without a limit (`50-carlink.conf` drop-ins) |
| no GPU for the screen session | drawn in software, slowly |

## Uninstall

```sh
sudo bash deploy/uninstall.sh             # keeps settings, keys and data
sudo bash deploy/uninstall.sh --purge     # deletes those as well, after a question
sudo reboot
```

It undoes the boot changes, restores replaced files and switches the services it had turned off
back on. Packages, bootloader settings and a Wi-Fi country set with `--wifi-country` stay.

## For developers

`deploy/tests/run.sh` checks the scripts without root or a Pi, in Git Bash or on Linux. It edits
sample boot files and runs the installer and uninstaller in a scratch folder.
`modprobe.d/` and `modules-load.d/` belong to the USB crate; the installer copies them.

### What has been tested

* On Windows (Git Bash): `bash -n` on every script and `tests/run.sh`, including install twice,
  uninstall and the refused options; `xmllint` on `labwc/rc.xml`.
* On a Pi 5: the installer, the USB overlay and role switch, simulated drives, YouTube and Waydroid.
* In the truck: the Pi did not become USB host at the CarPlay role switch, because the kernel's role
  knob does nothing while the truck powers the port. `carlinkd` now forces the mode
  (`docs/spec/01-usb-gadget.md`).
* **Not confirmed:** that fix in the truck, and with it everything after the role switch (picture,
  sound, touch and the voice button); Bluetooth calls without a login session; the location app.
* **Not run:** `shellcheck`. `tests/run.sh` uses it when it is installed.

### Known gaps

* A plain `cargo build` uses an alpha TLS library. The installer builds with the `tls-native`
  feature of `carlinkd` instead.
* gpsd cannot read `vehicle.nmea_fifo` (`/run/carlink/nmea`): that folder is private because the
  phone book passes through it. Nothing needs it at present.
* The dock width is a fixed number, while the shell works its own out from the size the truck
  reports. A wrong value leaves a gap or hides an edge of the app.
* The address is the Pi's own name, not `car.local` as in the specification. This needs no second
  mDNS name; the installer sets `http.hostname` to match.
