#!/bin/bash
# Waydroid (Android in a container) for Waze and Google Maps. Optional, and
# experimental on a Pi 5: see deploy/README.md. Run the commands in this order;
# each one checks what it needs. Nothing here signs in anywhere or accepts
# anything for you.
set -euo pipefail

DEPLOY=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib/text.sh
. "$DEPLOY/lib/text.sh"
# shellcheck source=lib/common.sh
. "$DEPLOY/lib/common.sh"

usage() {
    cat <<'EOF'
usage: sudo deploy/waydroid-setup.sh [--dry-run] <command>

  check                       is this kernel ready for Waydroid?
  kernel                      choose the 4 KiB page kernel and switch on PSI (reboot after)
  kernel-undo                 back to the default kernel (reboot after)
  install                     add the Waydroid package source and install it
  init gapps|vanilla          download the Android images (about 1 GB). "gapps" has
                              Google Play; Google's terms are between you and Google
  configure [--density N] [--software-gl] [--boot-film]
                              one full-screen window without zoom effects, screen
                              density, slow GPU fallback; without Android's opening
                              film, which keeps apps waiting (--boot-film: with it)
  location [APK]              install the app that gives Waze and Maps the car's position
                              (default: the one built in android/location-helper)
  certify                     show the Android ID to register with Google, and how
  status                      container, session and GPU state
EOF
}

if [ "${1:-}" = --dry-run ]; then DRY_RUN=1; shift; fi

kernel_problems() {
    local bad=0 config
    config=/boot/config-$(uname -r)
    if [ "$(getconf PAGESIZE)" != 4096 ]; then
        say "page size is $(getconf PAGESIZE), Android needs 4096: run the kernel command, then reboot"; bad=1
    fi
    if [ ! -r /proc/pressure/memory ] || ! cat /proc/pressure/memory >/dev/null 2>&1; then
        say "pressure information (PSI) is off: run the kernel command, then reboot"; bad=1
    fi
    if ! grep -qw binder /proc/filesystems && ! modprobe -q binder_linux 2>/dev/null &&
        ! grep -qw binder /proc/filesystems; then
        say "the kernel has no binder support (CONFIG_ANDROID_BINDERFS)"
        [ ! -r "$config" ] || grep -E 'CONFIG_ANDROID_BINDER' "$config" || true
        bad=1
    fi
    return $bad
}

need_waydroid() { pretend || [ -x /usr/bin/waydroid ] || die "Waydroid is not installed: run the install command"; }

# Sets keys in the [properties] section of waydroid.cfg.
waydroid_props() {
    local kv out
    out=$(cat)
    for kv in "$@"; do out=$(ini_set properties "${kv%%=*}" "${kv#*=}" <<<"$out"); done
    printf '%s\n' "$out"
}

cmd=${1:-}
[ $# -eq 0 ] || shift
case $cmd in check | kernel | kernel-undo | install | init | configure | location | certify | status) need_root ;; esac
case $cmd in
    check)
        if kernel_problems; then say "the kernel is ready for Waydroid"; else exit 1; fi
        ;;
    kernel)
        [ -e "$DEST/boot/firmware/overlays/carlink-dwc2.dtbo" ] || pretend ||
            die "run deploy/install.sh first"
        [ -e "$DEST/boot/firmware/kernel8.img" ] || pretend ||
            die "/boot/firmware/kernel8.img is missing: sudo apt install linux-image-rpi-v8"
        option_set KERNEL_4K 1
        write_config_txt
        edit_file /boot/firmware/cmdline.txt cmdline_edit +psi=1
        say "Reboot, then: sudo deploy/waydroid-setup.sh check"
        ;;
    kernel-undo)
        option_set KERNEL_4K ""
        write_config_txt
        edit_file /boot/firmware/cmdline.txt cmdline_edit -psi=1
        say "Reboot to use the default kernel again."
        ;;
    install)
        pretend || kernel_problems || die "fix the points above first"
        # The same two files that https://repo.waydro.id writes, without piping a
        # download into a root shell.
        if [ ! -s /usr/share/keyrings/waydroid.gpg ]; then
            tmp=$(mktemp)
            run curl --proto '=https' --tlsv1.2 -fsS https://repo.waydro.id/waydroid.gpg -o "$tmp"
            put_ready 0644 root:root "$tmp" /usr/share/keyrings/waydroid.gpg
            rm -f "$tmp"
        fi
        tmp=$(mktemp)
        echo "deb [signed-by=/usr/share/keyrings/waydroid.gpg] https://repo.waydro.id/ trixie main" >"$tmp"
        put_ready 0644 root:root "$tmp" /etc/apt/sources.list.d/waydroid.list
        # Android may wait; the car may not.
        # waydroid-net.sh prefers iptables-legacy, whose ip_tables module the Pi
        # kernels from 6.18 on do not have. These two stand in front of it.
        for f in iptables ip6tables; do
            printf '#!/bin/sh\nexec /usr/sbin/%s-nft "$@"\n' "$f" >"$tmp"
            put_ready 0755 root:root "$tmp" "/usr/libexec/carlink/waydroid-bin/$f-legacy"
        done
        cat >"$tmp" <<'EOF'
[Unit]
After=carlinkd.service
[Service]
Environment=PATH=/usr/libexec/carlink/waydroid-bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
EOF
        put_ready 0644 root:root "$tmp" /etc/systemd/system/waydroid-container.service.d/10-carlink.conf
        rm -f "$tmp"
        run apt-get update
        run env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-remove curl sqlite3 iptables waydroid
        run systemctl daemon-reload
        run systemctl try-restart waydroid-container.service
        say "Next: sudo deploy/waydroid-setup.sh init gapps"
        ;;
    init)
        need_waydroid
        case ${1:-} in
            gapps) type=GAPPS ;;
            vanilla) type=VANILLA ;;
            *) usage >&2; die "init needs gapps or vanilla" ;;
        esac
        if [ -f /var/lib/waydroid/waydroid.cfg ] && [ "${2:-}" != --again ]; then
            die "Waydroid already has images; to replace them: init $1 --again"
        fi
        run waydroid init -f -s "$type"
        run systemctl enable --now waydroid-container.service
        say "Next: sudo deploy/waydroid-setup.sh configure"
        ;;
    configure)
        need_waydroid
        props=() film=1
        while [ $# -gt 0 ]; do
            case $1 in
                --density)
                    [[ ${2:-} =~ ^[1-9][0-9]{2}$ ]] || die "--density must be 100 to 999 (270 is a good start)"
                    props+=("ro.sf.lcd_density=$2"); shift ;;
                --software-gl) props+=(ro.hardware.gralloc=default ro.hardware.egl=swiftshader) ;;
                --boot-film) film=0 ;;
                *) usage >&2; die "unknown option: $1" ;;
            esac
            shift
        done
        [ ${#props[@]} -gt 0 ] || props=(ro.sf.lcd_density=270)
        # Android plays its opening film to the end before it says that it has started:
        # about 8 s in which it does nothing else.
        props+=("debug.sf.nobootanimation=$film")
        if [ ! -f "$DEST/var/lib/waydroid/waydroid.cfg" ] && ! pretend; then die "run the init command first"; fi
        edit_file /var/lib/waydroid/waydroid.cfg waydroid_props "${props[@]}"
        run waydroid upgrade -o
        run systemctl is-active --quiet carlink-compositor || die "the screen session is not running: sudo systemctl start carlink-compositor"
        as_carlink waydroid session stop || true
        # The session command stays in the foreground, so it gets its own unit.
        run systemd-run --quiet --collect --unit=carlink-waydroid-setup --uid=carlink \
            --setenv=HOME=/var/lib/carlink --setenv="XDG_RUNTIME_DIR=/run/user/$(carlink_uid)" \
            --setenv="DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(carlink_uid)/bus" \
            --setenv=WAYLAND_DISPLAY=wayland-carlink --setenv=XDG_SESSION_TYPE=wayland \
            /usr/bin/waydroid session start
        ok=0
        for _ in $(seq 60); do
            # "prop set" needs a booted Android.
            if as_carlink waydroid prop set persist.waydroid.multi_windows false; then
                if pretend || [ "$(as_carlink waydroid prop get persist.waydroid.multi_windows 2>/dev/null | tail -1)" = false ]; then ok=1; break; fi
            fi
            sleep 2
        done
        [ $ok = 1 ] || die "Android did not start within two minutes: journalctl -u carlink-waydroid-setup, waydroid log"
        # Its window is as large as the largest part of the car's screen from its next
        # start on; the daemon only changes what is drawn in it.
        as_carlink waydroid prop set persist.waydroid.width 1920
        as_carlink waydroid prop set persist.waydroid.height 882
        # An Android that sleeps shows a black window until it is woken.
        as_carlink waydroid prop set persist.waydroid.suspend false
        run waydroid shell -- settings put system screen_off_timeout 2147483647
        run waydroid shell -- settings put global stay_on_while_plugged_in 7
        # The thin line and the swipes of a phone instead of three buttons.
        run waydroid shell -- cmd overlay enable-exclusive --category com.android.internal.systemui.navbar.gestural
        # Dark to begin with; carlinkd changes it with day and night.
        run waydroid shell -- cmd uimode night yes
        # Apps come and go without a zoom. animator_duration_scale stays as it is:
        # the apps move their own content with it.
        run waydroid shell -- settings put global window_animation_scale 0
        run waydroid shell -- settings put global transition_animation_scale 0
        as_carlink waydroid session stop
        say "Done. Next, for Google Play: sudo deploy/waydroid-setup.sh certify"
        ;;
    location)
        need_waydroid
        apk=${1:-$(dirname "$DEPLOY")/android/location-helper/build/fordpilink-location.apk}
        [ -f "$apk" ] || pretend || die "$apk does not exist: build it first, see android/location-helper/README.md"
        say "Android must be running (open any Android app on the FordPiLink screen first)."
        # A copy, because the carlink user cannot read the home directory of pi.
        tmp=$(mktemp -d)
        trap 'rm -rf "$tmp"' EXIT
        chmod 0755 "$tmp"
        run install -m 0644 "$apk" "$tmp/fordpilink-location.apk"
        before=
        if ! pretend; then before=$(android_app_time org.fordpilink.location); fi
        say "Look at the FordPiLink screen now: Google Play Protect may ask there first. Tap \"Install anyway\"."
        as_carlink waydroid app install "$tmp/fordpilink-location.apk"
        if ! pretend; then
            wait_for_app org.fordpilink.location "$before" 60 || die "the app is not installed or updated yet, see above"
        fi
        say "Done. carlinkd gives it the right to set the position and starts it."
        ;;
    certify)
        need_waydroid
        if ! grep -qs com.android.vending "$DEST/etc/carlink/carlink.toml"; then
            say "Google Play has no tile yet. Add to /etc/carlink/carlink.toml (the heading only if it is not there yet):"
            say "  [apps.waydroid]"
            say '  extra_apps = [["com.android.vending", "Google Play"]]'
            say "then: sudo systemctl restart carlinkd"
        fi
        say "Android must be running (open Google Play on the FordPiLink screen first)."
        if ! pretend; then
            id=$(waydroid shell -- sh -c "sqlite3 /data/data/*/*/gservices.db 'select value from main where name = \"android_id\";'" 2>/dev/null | tr -dc '0-9' || true)
            [ -n "$id" ] || die "no Android ID yet: wait a few minutes after the first start of Google Play, then try again"
            say "Android ID: $id"
        fi
        cat <<'EOF'
Do this yourself, once, in a browser on your own computer:
  1. Open https://www.google.com/android/uncertified and sign in with your Google account.
  2. Enter the Android ID above and register it.
  3. Wait 10 to 30 minutes, then restart the Pi.
  4. Open Google Play on the FordPiLink screen, sign in, and install Waze and Google Maps.
EOF
        ;;
    status)
        need_waydroid
        run systemctl --no-pager --lines=0 status waydroid-container.service || true
        as_carlink waydroid status || true
        say "GPU (V3D is accelerated, SwiftShader is slow software drawing):"
        if ! pretend; then waydroid shell -- dumpsys SurfaceFlinger 2>/dev/null | grep -m1 GLES || say "  Android is not running"; fi
        ;;
    -h | --help) usage ;;
    *) usage >&2; exit 2 ;;
esac
