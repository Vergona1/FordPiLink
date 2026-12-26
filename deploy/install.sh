#!/bin/bash
# Installs FordPiLink on a Raspberry Pi 5 with Raspberry Pi OS trixie.
# Can be run again at any time: unchanged files stay, changed ones are replaced,
# files that were there before are kept in /var/lib/fordpilink-install/original.
# It never reboots and never makes the root file system read-only.
# deploy/README.md is the guide.
set -euo pipefail

DEPLOY=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(dirname "$DEPLOY")
# shellcheck source=lib/text.sh
. "$DEPLOY/lib/text.sh"
# shellcheck source=lib/common.sh
. "$DEPLOY/lib/common.sh"

DEFAULT_STEPS="packages user config build modules udev sysctl network bluetooth audio compositor sudoers units usb-overlay boot-tuning enable"
OPTIONAL_STEPS="gpsd eeprom"

usage() {
    cat <<EOF
usage: sudo deploy/install.sh [options]

Steps, in order (all run unless --steps is given):
  $DEFAULT_STEPS
Only on request:
  $OPTIONAL_STEPS

  --steps a,b       run only these steps
  --skip a,b        leave these steps out
  --with a,b        run these on-request steps as well
  --prebuilt DIR    install carlinkd, carlink-shell, carlink-probe and
                    carlink-intent from DIR instead of building here
  --build-user NAME user that runs cargo (default: the user who called sudo)
  --jobs N          parallel compiler jobs (default 4)
  --no-librespot    build without the built-in Spotify Connect player
  --dock-width PX   space for the dock beside apps (default 148, for screens 882 high)
  --arm-freq MHZ    cap the CPU clock, for example 1500; "off" removes the cap
  --hdmi on|off     "off" disables both HDMI outputs to save a little power
  --wifi-country XX set the Wi-Fi country on the kernel command line
  --start           also start the services now
  --force           skip the check for a Pi 5 with trixie
  --dry-run         show what would happen, change nothing
EOF
}

STEPS=$DEFAULT_STEPS SKIP="" PREBUILT="" BUILD_USER=${SUDO_USER:-} JOBS=4
LIBRESPOT=1 WIFI_COUNTRY="" START=0 FORCE=0 ARM_FREQ="" HDMI=""
DOCK_WIDTH=$(option_get DOCK_WIDTH)
# Not a choice of yours: earlier versions stored their default here.
[ "$DOCK_WIDTH" != 116 ] || DOCK_WIDTH=""

need_value() { [ $# -ge 2 ] && [ -n "$2" ] || die "$1 needs a value"; }
while [ $# -gt 0 ]; do
    case $1 in
        --steps) need_value "$@"; STEPS=${2//,/ }; shift ;;
        --skip) need_value "$@"; SKIP="$SKIP ${2//,/ }"; shift ;;
        --with) need_value "$@"; STEPS="$STEPS ${2//,/ }"; shift ;;
        --prebuilt) need_value "$@"; PREBUILT=$2; shift ;;
        --build-user) need_value "$@"; BUILD_USER=$2; shift ;;
        --jobs) need_value "$@"; JOBS=$2; shift ;;
        --no-librespot) LIBRESPOT=0 ;;
        --dock-width) need_value "$@"; DOCK_WIDTH=$2; shift ;;
        --arm-freq) need_value "$@"; ARM_FREQ=$2; shift ;;
        --hdmi) need_value "$@"; HDMI=$2; shift ;;
        --wifi-country) need_value "$@"; WIFI_COUNTRY=$2; shift ;;
        --start) START=1 ;;
        --force) FORCE=1 ;;
        --dry-run) DRY_RUN=1 ;;
        -h | --help) usage; exit 0 ;;
        *) usage >&2; die "unknown option: $1" ;;
    esac
    shift
done
DOCK_WIDTH=${DOCK_WIDTH:-148}

[[ $JOBS =~ ^[1-9][0-9]?$ ]] || die "--jobs must be 1 to 99"
[[ $DOCK_WIDTH =~ ^[0-9]{1,3}$ ]] || die "--dock-width must be 0 to 999"
[ -z "$ARM_FREQ" ] || [[ $ARM_FREQ =~ ^(off|1[0-9]{3}|2[0-4][0-9]{2})$ ]] || die "--arm-freq must be 1000 to 2499, or off"
[ -z "$HDMI" ] || [[ $HDMI =~ ^(on|off)$ ]] || die "--hdmi must be on or off"
[ -z "$WIFI_COUNTRY" ] || [[ $WIFI_COUNTRY =~ ^[A-Z]{2}$ ]] || die "--wifi-country must be two capital letters"
for s in $STEPS $SKIP; do
    [[ " $DEFAULT_STEPS $OPTIONAL_STEPS " == *" $s "* ]] || die "unknown step: $s"
done

wants() { [[ " $STEPS " == *" $1 "* && " $SKIP " != *" $1 "* ]]; }

preflight() {
    pretend && return 0
    [ "$FORCE" = 1 ] && return 0
    [ "$(uname -m)" = aarch64 ] || die "this is not a 64-bit Raspberry Pi (use --dry-run to look around)"
    grep -q '^VERSION_CODENAME=trixie' /etc/os-release || die "Raspberry Pi OS trixie is needed (--force to try anyway)"
    tr -d '\0' </proc/device-tree/model 2>/dev/null | grep -q 'Raspberry Pi 5' || die "this is not a Raspberry Pi 5 (--force to try anyway)"
}

step_packages() {
    local pkgs=(
        # screen
        labwc wlr-randr chromium ffmpeg fonts-dejavu-core fonts-inter
        fonts-noto-color-emoji grim wlrctl
        libegl1 libgles2 libgl1-mesa-dri libwayland-client0 libwayland-egl1
        libwayland-cursor0 libxkbcommon0 libxkbcommon-x11-0
        # sound and phone; dbus-user-session gives the carlink user a session bus
        pipewire pipewire-pulse pipewire-bin wireplumber libspa-0.2-bluetooth
        rtkit bluez bluez-obexd dbus-user-session
        # system
        network-manager avahi-daemon sudo kmod libcap2-bin device-tree-compiler
        raspi-utils rpi-eeprom ca-certificates
    )
    if [ -z "$PREBUILT" ]; then pkgs+=(build-essential pkg-config cmake clang); fi
    run apt-get update
    # --no-remove: stop instead of taking something of yours away.
    run env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-remove --no-install-recommends "${pkgs[@]}"
}

step_user() {
    if pretend || ! id -u "$CARLINK_USER" >/dev/null 2>&1; then
        run useradd --system --user-group --home-dir /var/lib/carlink --no-create-home \
            --shell /usr/sbin/nologin --comment "FordPiLink services" "$CARLINK_USER"
    fi
    local g
    for g in video render input dialout bluetooth pipewire; do
        if pretend || getent group "$g" >/dev/null; then run usermod -aG "$g" "$CARLINK_USER"; fi
    done
    run install -d -m 0750 -o carlink -g carlink /var/lib/carlink
    # Made by carlink, not by root: "install -d -o" would hand over whatever a
    # symbolic link in there points to.
    run runuser -u "$CARLINK_USER" -- mkdir -p -m 0750 /var/lib/carlink/log
    run install -d -m 0755 -o root -g root /etc/carlink
    run install -d -m 0700 -o carlink -g carlink /etc/carlink/secrets
    # Starts the user manager (PipeWire, session bus) at boot without a login.
    run loginctl enable-linger "$CARLINK_USER"
}

step_config() {
    local conf=/etc/carlink/carlink.toml tmp
    put 0644 root:root "$DEPLOY/carlink.example.toml" /usr/share/doc/fordpilink/carlink.example.toml
    if [ -e "$DEST$conf" ]; then
        say "kept: $conf"
        [ "$(toml_get shell spawn <"$DEST$conf")" = false ] ||
            warn "$conf: set spawn = false under [shell]; carlink-shell.service starts the UI"
        case $(toml_get general log_level <"$DEST$conf") in
            *debug* | *trace*) warn "$conf: log_level under [general] writes very much; use \"info\" for driving" ;;
        esac
        return 0
    fi
    tmp=$(mktemp)
    cat >"$tmp" <<EOF
# FordPiLink settings. Only what differs from the defaults. The keys are listed
# in /usr/share/doc/fordpilink/carlink.example.toml, those without a default
# value (such as nav.home) in docs/ARCHITECTURE.md section 8. No API keys or
# passwords here: use "sudo fordpilink key openai".

[shell]
# carlink-shell.service starts the UI.
spawn = false

[http]
# Address for "send to car" from the phone: http://<hostname>.local:8787
hostname = "$(hostname)"
EOF
    # Not in the manifest: from now on this file is the owner's.
    run install -D -m 0644 -o root -g root "$tmp" "$conf"
    if [ -n "$DEST" ]; then install -D -m 0644 "$tmp" "$DEST$conf"; fi
    rm -f "$tmp"
}

# As the build user, with its own home and a clean environment.
as_builder() { run runuser -u "$BUILD_USER" -- env HOME="$(getent passwd "$BUILD_USER" | cut -d: -f6)" CARGO_TARGET_DIR="$REPO/target" CARGO_BUILD_JOBS="$JOBS" "$@"; }

find_cargo() {
    local home c v
    home=$(getent passwd "$BUILD_USER" | cut -d: -f6)
    for c in "$home/.cargo/bin/cargo" /usr/bin/cargo; do
        [ -x "$c" ] || continue
        v=$(cd / && runuser -u "$BUILD_USER" -- env HOME="$home" "$c" --version 2>/dev/null | cut -d' ' -f2) || continue
        [ -n "$v" ] || continue
        if [ "$(printf '1.90.0\n%s\n' "$v" | sort -V | head -1)" = 1.90.0 ]; then echo "$c"; return 0; fi
    done
    return 1
}

step_build() {
    local dir cargo features manifest=$REPO/crates/carlinkd/Cargo.toml b
    if [ -n "$PREBUILT" ]; then
        dir=$PREBUILT
    else
        dir=$REPO/target/release
        # Every binary comes out of one cargo call, so the features below reach the
        # libraries inside carlinkd as well.
        features=carlink-media/openh264
        [ "$LIBRESPOT" = 0 ] || features+=,carlink-apps/librespot
        # ARCHITECTURE section 9: a C-backed TLS provider for the real thing.
        if grep -q '^tls-native *=' "$manifest"; then
            features+=,carlinkd/tls-native
        else
            warn "carlinkd has no tls-native feature yet: this build uses the alpha rustls-rustcrypto TLS"
        fi
        if pretend; then
            cargo=cargo BUILD_USER=${BUILD_USER:-pi}
            as_builder() { run runuser -u "$BUILD_USER" -- "$@"; }
        else
            [ -n "$BUILD_USER" ] && [ "$BUILD_USER" != root ] || die "say who builds: --build-user pi"
            if ! cargo=$(find_cargo); then
                # trixie's own rustc is too old; its rustup package fetches the
                # current stable toolchain into the home directory of that user.
                run apt-get install -y --no-remove rustup
                as_builder rustup toolchain install stable --profile minimal
                as_builder rustup default stable
                cargo=$(find_cargo) || die "no Rust 1.90 or newer after installing rustup"
            fi
        fi
        say "building with $cargo as $BUILD_USER, features $features (this takes a while the first time)"
        as_builder "$cargo" build --release --locked --manifest-path "$REPO/Cargo.toml" \
            -p carlinkd -p carlink-shell -p carlink-usb -p carlink-apps -p carlink-media \
            --features "$features"
    fi
    if pretend; then
        say "would install: carlinkd, carlink-shell, carlink-probe, carlink-intent from $dir"
        return 0
    fi
    for b in carlinkd carlink-shell carlink-probe carlink-intent; do
        [ -f "$dir/$b" ] || die "$dir/$b is missing"
        # ELF header: 64-bit, machine 0xB7 = AArch64.
        [ "$(od -An -tx1 -N20 "$dir/$b" | tr -d ' \n' | sed -E 's/^7f454c4602.{26}(b700)$/\1/')" = b700 ] ||
            die "$dir/$b is not a 64-bit ARM program"
    done
    # 0750: the file capabilities below are nearly root, so only carlink may run it.
    put_ready 0750 root:carlink "$dir/carlinkd" /usr/local/bin/carlinkd
    put_ready 0755 root:root "$dir/carlink-shell" /usr/local/bin/carlink-shell
    put_ready 0755 root:root "$dir/carlink-probe" /usr/local/bin/carlink-probe
    put_ready 0755 root:root "$dir/carlink-intent" /usr/libexec/carlink-intent
    # configfs, FunctionFS mounts and the role switch (rawio: the USB port's
    # registers, crates/carlink-usb/src/dwc2.rs); the TAP and its sysctls;
    # setting the clock from GPS. Not passed on to the programs it starts.
    setcap cap_sys_admin,cap_dac_override,cap_net_admin,cap_net_raw,cap_sys_time,cap_sys_rawio=ep /usr/local/bin/carlinkd
}

step_modules() {
    local f name tmp ncm=""
    [ ! -f "$DEST/etc/carlink/carlink.toml" ] || ncm=$(toml_get usb ncm <"$DEST/etc/carlink/carlink.toml")
    for f in "$DEPLOY"/modules-load.d/*.conf; do
        [ -e "$f" ] || die "no files in deploy/modules-load.d"
        put 0644 root:root "$f" "/etc/modules-load.d/$(basename "$f")"
    done
    tmp=$(mktemp)
    printf '# The virtual touchscreen of carlinkd.\nuinput\n' >"$tmp"
    put_ready 0644 root:root "$tmp" /etc/modules-load.d/carlink-input.conf
    rm -f "$tmp"
    for f in "$DEPLOY"/modprobe.d/*.conf; do
        [ -e "$f" ] || die "no files in deploy/modprobe.d"
        name=/etc/modprobe.d/$(basename "$f")
        if [ "$ncm" = kernel ] && grep -q '^blacklist cdc_ncm' "$f"; then
            unput "$name"
            say "left out: $name (usb.ncm is \"kernel\")"
        else
            put 0644 root:root "$f" "$name"
        fi
    done
    run systemctl restart systemd-modules-load.service || warn "some modules did not load; see: systemctl status systemd-modules-load"
}

step_udev() {
    put 0644 root:root "$DEPLOY/udev/70-carlink.rules" /etc/udev/rules.d/70-carlink.rules
    run udevadm control --reload
    run udevadm trigger --subsystem-match=misc --subsystem-match=tty
}

step_sysctl() {
    put 0644 root:root "$DEPLOY/sysctl/90-carlink.conf" /etc/sysctl.d/90-carlink.conf
    put 0644 root:root "$DEPLOY/journald/50-carlink.conf" /etc/systemd/journald.conf.d/50-carlink.conf
    run sysctl -q -p /etc/sysctl.d/90-carlink.conf || warn "some sysctls were refused"
    run install -d -m 2755 -o root -g systemd-journal /var/log/journal
    run systemctl restart systemd-journald
}

step_network() {
    put 0644 root:root "$DEPLOY/network/90-carlink.conf" /etc/NetworkManager/conf.d/90-carlink.conf
    # carlinkd chooses the network. Saving and removing one is done by carlink-intent.
    put 0644 root:root "$DEPLOY/polkit/50-carlink-wifi.rules" /etc/polkit-1/rules.d/50-carlink-wifi.rules
    put 0644 root:root "$DEPLOY/network/10-carlink-tap.link" /etc/systemd/network/10-carlink-tap.link
    put 0644 root:root "$DEPLOY/network/10-carlink-ncm.link" /etc/systemd/network/10-carlink-ncm.link
    # carlinkd answers mDNS on the car link itself; a second responder there
    # confuses the car.
    edit_file /etc/avahi/avahi-daemon.conf ini_set server allow-interfaces wlan0,eth0
    put 0644 root:root "$DEPLOY/systemd/keep-running/system.conf" /etc/systemd/system/avahi-daemon.service.d/50-carlink.conf
    run systemctl daemon-reload
    # "reload" keeps the Wi-Fi connection, and with it your SSH session, up.
    run systemctl reload NetworkManager
    run systemctl restart avahi-daemon
}

# From 5.86 on, BlueZ has a hands-free part of its own that competes with the one
# of PipeWire. Only a warning: which version is installed is the owner's choice.
check_bluez() { # <version of the Debian package>
    if [[ ! $1 =~ ^([0-9]+:)?([0-9]{1,4})\.([0-9]{1,4})([^0-9].*)?$ ]]; then
        say "the version of BlueZ could not be read, so it was not checked"
        return 0
    fi
    local major=$((10#${BASH_REMATCH[2]})) minor=$((10#${BASH_REMATCH[3]}))
    if [ "$major" -gt 5 ] || { [ "$major" = 5 ] && [ "$minor" -ge 86 ]; }; then
        warn "BlueZ $major.$minor competes with PipeWire for calls, they may have no sound; see Problems in deploy/README.md"
    fi
}

bluetooth_conf() {
    # 0x200408: audio service, hands-free device. The name comes from carlinkd.
    ini_set General Class 0x200408 | ini_set General FastConnectable true | ini_set Policy AutoEnable true
}
step_bluetooth() {
    # shellcheck disable=SC2016 # filled in by dpkg-query
    check_bluez "$(dpkg-query -W -f '${Version}' bluez 2>/dev/null || true)"
    edit_file /etc/bluetooth/main.conf bluetooth_conf
    put 0644 root:root "$DEPLOY/systemd/keep-running/system.conf" /etc/systemd/system/bluetooth.service.d/50-carlink.conf
    run systemctl daemon-reload
    run systemctl enable bluetooth
    run systemctl restart bluetooth
}

step_audio() {
    local home=/var/lib/carlink/.config u
    put 0644 carlink:carlink "$DEPLOY/audio/50-carlink-wireplumber.conf" $home/wireplumber/wireplumber.conf.d/50-carlink.conf
    put 0644 root:root "$DEPLOY/audio/50-carlink-wireplumber-others.conf" /etc/wireplumber/wireplumber.conf.d/50-carlink.conf
    put 0644 carlink:carlink "$DEPLOY/audio/50-carlink-pipewire.conf" $home/pipewire/pipewire.conf.d/50-carlink.conf
    for u in pipewire pipewire-pulse wireplumber; do
        put 0644 root:root "$DEPLOY/systemd/keep-running/user.conf" "/etc/systemd/user/$u.service.d/50-carlink.conf"
    done
    # A session that already runs reads them now, the others when they start.
    run systemctl --user -M carlink@ daemon-reload || true
    run systemctl --global enable pipewire.socket pipewire-pulse.socket wireplumber.service
}

step_compositor() {
    if [ "$DOCK_WIDTH" = 148 ]; then option_set DOCK_WIDTH ""; else option_set DOCK_WIDTH "$DOCK_WIDTH"; fi
    local dock
    dock=$(toml_get apps.waydroid dock_px <"$DEST/etc/carlink/carlink.toml" 2>/dev/null || true)
    [ "${dock:-148}" = "$DOCK_WIDTH" ] ||
        warn "/etc/carlink/carlink.toml: dock_px under [apps.waydroid] is ${dock:-148}, but the dock is $DOCK_WIDTH wide; make them equal"
    put 0644 root:root "$DEPLOY/labwc/rc.xml" /etc/carlink/labwc/rc.xml
    put 0755 root:root "$DEPLOY/bin/compositor" /usr/libexec/carlink/compositor
    put 0755 root:root "$DEPLOY/bin/wait-wayland" /usr/libexec/carlink/wait-wayland
}

step_sudoers() {
    local tmp
    tmp=$(mktemp)
    sed 's/\r$//' "$DEPLOY/sudoers/carlink-intent" >"$tmp"
    # A broken sudoers file locks everybody out of sudo: check before, and check
    # the whole set after.
    run visudo -c -q -f "$tmp" || { rm -f "$tmp"; die "deploy/sudoers/carlink-intent did not pass visudo, not installed"; }
    put_ready 0440 root:root "$tmp" /etc/sudoers.d/carlink-intent
    rm -f "$tmp"
    run visudo -c -q || { unput /etc/sudoers.d/carlink-intent; die "sudoers does not check out with our file, removed it again"; }
}

step_units() {
    local u
    put 0755 root:root "$DEPLOY/bin/probe-guard" /usr/libexec/carlink/probe-guard
    put 0755 root:root "$DEPLOY/bin/wifi-back" /usr/libexec/carlink/wifi-back
    put 0755 root:root "$DEPLOY/bin/fordpilink" /usr/local/sbin/fordpilink
    for u in carlinkd carlink-compositor carlink-shell carlink-probe carlink-wifi-on carlink-mend carlink-mend-later; do
        put 0644 root:root "$DEPLOY/systemd/$u.service" "/etc/systemd/system/$u.service"
    done
    for u in system user; do
        put 0644 root:root "$DEPLOY/systemd/slices/weight.conf" "/etc/systemd/system/$u.slice.d/50-carlink.conf"
    done
    run systemctl daemon-reload
    for u in carlinkd carlink-compositor carlink-shell carlink-probe carlink-wifi-on carlink-mend carlink-mend-later; do
        run systemd-analyze verify "/etc/systemd/system/$u.service" || warn "systemd reports a problem in $u.service (see above)"
    done
}

step_usb_overlay() {
    local tmp dtb=/boot/firmware/bcm2712-rpi-5-b.dtb
    if pretend; then
        say "would build: /boot/firmware/overlays/carlink-dwc2.dtbo"
    else
        tmp=$(mktemp -d)
        dtc -q -@ -I dts -O dtb -o "$tmp/o.dtbo" "$DEPLOY/overlays/carlink-dwc2.dts" || die "dtc could not build the USB overlay"
        # Proves that the overlay applies to this Pi before the firmware tries.
        if [ -f "$dtb" ] && command -v fdtoverlay >/dev/null; then
            fdtoverlay -i "$dtb" -o "$tmp/merged.dtb" "$tmp/o.dtbo" || die "the USB overlay does not fit $dtb, config.txt not changed"
        fi
        put_ready 0755 root:root "$tmp/o.dtbo" /boot/firmware/overlays/carlink-dwc2.dtbo
        rm -rf "$tmp"
    fi
    # The stock "USB gadget mode" would occupy the USB controller.
    if pretend || systemctl cat rpi-usb-gadget.service >/dev/null 2>&1; then
        disable_unit rpi-usb-gadget.service
    fi
    write_config_txt
}

# Disables a unit and remembers that it was enabled, for uninstall.sh.
disable_unit() {
    if pretend; then run systemctl disable --now "$1"; return 0; fi
    [ "$(systemctl is-enabled "$1" 2>/dev/null || true)" = enabled ] || return 0
    mkdir -p "$STATE"
    grep -qxF "$1" "$STATE/disabled-units" 2>/dev/null || echo "$1" >>"$STATE/disabled-units"
    systemctl disable --now "$1"
    say "disabled: $1"
}

step_boot_tuning() {
    local u target
    option_set TUNING 1
    case $ARM_FREQ in '') ;; off) option_set ARM_FREQ "" ;; *) option_set ARM_FREQ "$ARM_FREQ" ;; esac
    case $HDMI in off) option_set NO_HDMI 1 ;; on) option_set NO_HDMI "" ;; esac
    # Without the overlay step our block would name a file that is not there.
    if [ -e "$DEST/boot/firmware/overlays/carlink-dwc2.dtbo" ] || pretend; then
        write_config_txt
    else
        warn "config.txt not changed: run the usb-overlay step first"
    fi
    # No splash: nobody sees it, and it runs before the services.
    local edits=(-console=serial0,115200 -splash +quiet)
    [ -z "$WIFI_COUNTRY" ] || edits+=("+cfg80211.ieee80211_regdom=$WIFI_COUNTRY")
    edit_file /boot/firmware/cmdline.txt cmdline_edit "${edits[@]}"
    # cups.service comes after its socket and path: disabling it takes them along,
    # and then they would not be remembered for uninstall.sh.
    # SSH, Tailscale and Raspberry Pi Connect are deliberately not in this list.
    # fordpilink-diag (from wifi/firstrun.sh) writes to the FAT boot partition in the
    # first nine minutes of every start: a power cut in the truck could damage it.
    for u in NetworkManager-wait-online.service apt-daily.timer apt-daily-upgrade.timer \
        man-db.timer ModemManager.service cups.socket cups.path cups.service cups-browsed.service \
        triggerhappy.service fordpilink-diag.service broncolink-diag.service; do
        disable_unit "$u"
    done
    if pretend; then
        run systemctl set-default multi-user.target
    else
        target=$(systemctl get-default)
        if [ "$target" != multi-user.target ]; then
            [ -f "$STATE/default-target" ] || echo "$target" >"$STATE/default-target"
            systemctl set-default multi-user.target
            say "the desktop no longer starts at boot (it was $target)"
        fi
        # First-boot provisioning is over; it costs seconds on every boot.
        if command -v cloud-init >/dev/null && [ ! -e /etc/cloud/cloud-init.disabled ]; then
            if cloud_init_done; then
                mkdir -p "$STATE"
                touch /etc/cloud/cloud-init.disabled "$STATE/cloud-init-disabled"
                say "disabled: cloud-init"
            else
                warn "cloud-init has not finished and stays on; see: cloud-init status --long"
            fi
        fi
    fi
}

step_gpsd() {
    run env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-remove --no-install-recommends gpsd
    # USB receivers are added by gpsd's own udev rules. OBD adapters are not:
    # udev/70-carlink.rules takes them out.
    run systemctl enable --now gpsd.socket
    say "to use the receiver, add to /etc/carlink/carlink.toml:"
    say "  [vehicle.gpsd]"
    say "  enabled = true"
}

step_eeprom() {
    local tmp root
    if pretend; then say "would change the bootloader settings (PSU_MAX_CURRENT and others)"; return 0; fi
    tmp=$(mktemp -d)
    rpi-eeprom-config >"$tmp/old"
    mkdir -p "$STATE/original"
    [ -e "$STATE/original/eeprom.conf" ] || cp "$tmp/old" "$STATE/original/eeprom.conf"
    root=$(findmnt -no SOURCE /)
    eeprom_conf "$root" <"$tmp/old" >"$tmp/new"
    if cmp -s "$tmp/old" "$tmp/new"; then
        say "bootloader settings are already right"
    else
        diff -u "$tmp/old" "$tmp/new" || true
        rpi-eeprom-config --apply "$tmp/new"
        REBOOT_NEEDED=1
        say "the bootloader is updated at the next boot: do that one on a good power supply"
    fi
    rm -rf "$tmp"
}
eeprom_conf() { # <root device>; spec 05 section 7
    local filter=(ini_set all PSU_MAX_CURRENT 3000)
    "${filter[@]}" | ini_set all POWER_OFF_ON_HALT 1 | ini_set all BOOT_UART 0 |
        ini_set all NET_INSTALL_ENABLED 0 | ini_set all NET_INSTALL_AT_POWER_ON 0 | ini_set all WAIT_FOR_POWER_BUTTON 0 |
        case $1 in
            # SD card only, and only when this system really runs from it.
            /dev/mmcblk0*) ini_set all BOOT_ORDER 0xf1 ;;
            *) cat ;;
        esac
}

step_enable() {
    # In probe mode too: it is what brings a Wi-Fi back that was switched off.
    run systemctl enable carlink-wifi-on
    # Not started now: they check what the last power cut has left, before others start.
    run systemctl enable carlink-mend carlink-mend-later
    # In probe mode the daemon stays off until "fordpilink normal".
    if ! pretend && systemctl is-enabled --quiet carlink-probe 2>/dev/null; then
        warn "probe mode is on: carlinkd stays disabled (sudo fordpilink normal)"
        run systemctl enable carlink-compositor carlink-shell
        return 0
    fi
    run systemctl enable carlinkd carlink-compositor carlink-shell
    if [ "$START" = 1 ]; then run systemctl restart carlink-compositor carlink-shell carlinkd; fi
}

need_root
preflight
for s in $DEFAULT_STEPS $OPTIONAL_STEPS; do
    wants "$s" || continue
    step "$s"
    "step_${s//-/_}"
done

# The power may go at any time after this.
pretend || sync

echo
if [ "$REBOOT_NEEDED" = 1 ]; then
    say "Boot files changed (originals: /boot/firmware/*.fordpilink-orig). Reboot when it suits you: sudo reboot"
fi
if wants build && old_version_runs; then
    say "The services still run the version they were started with. To use the installed one:"
    say "  sudo systemctl restart carlink-compositor carlink-shell carlinkd"
    say "Not in the truck: it cuts the power of the Pi when carlinkd restarts. There the next start does it."
elif wants enable; then
    say "Next: sudo fordpilink key openai, then the truck power test in deploy/README.md."
fi
