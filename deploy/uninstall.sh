#!/bin/bash
# Takes FordPiLink off the Pi again: stops the services, removes every file
# install.sh recorded, puts replaced files back and undoes the boot changes.
# Packages stay. Settings, keys and data stay unless --purge is given.
set -euo pipefail

DEPLOY=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib/text.sh
. "$DEPLOY/lib/text.sh"
# shellcheck source=lib/common.sh
. "$DEPLOY/lib/common.sh"

PURGE=0 YES=0
for a in "$@"; do
    case $a in
        --purge) PURGE=1 ;;
        --yes) YES=1 ;;
        --dry-run) DRY_RUN=1 ;;
        *)
            echo "usage: sudo deploy/uninstall.sh [--purge] [--yes] [--dry-run]"
            echo "  --purge  also delete /etc/carlink (keys!), /var/lib/carlink, /var/lib/carlink-keep and the carlink user"
            [ "$a" = --help ] || [ "$a" = -h ] || die "unknown option: $a"
            exit 0 ;;
    esac
done
need_root
[ -f "$MANIFEST" ] || die "nothing to do: $MANIFEST does not exist"

if [ "$PURGE" = 1 ] && [ "$YES" = 0 ] && ! pretend; then
    say "--purge deletes your keys, Bluetooth contacts cache, Android data and all FordPiLink settings."
    read -rp "Type purge to go on: " answer
    [ "$answer" = purge ] || die "stopped, nothing changed"
fi

step "services"
for u in carlink-shell carlinkd carlink-probe carlink-compositor carlink-wifi-on carlink-mend carlink-mend-later; do
    run systemctl disable --now "$u.service" || true
done

step "boot files"
# The exact reverse of our edits, not the old copy: later edits of yours stay.
edit_file /boot/firmware/config.txt config_txt_strip
orig=$STATE/original/boot/firmware/cmdline.txt
if [ -f "$orig" ]; then
    has() { [[ " $(tr -d '\r\n' <"$orig") " == *" $1 "* ]]; }
    edits=()
    has quiet || edits+=(-quiet)
    has psi=1 || edits+=(-psi=1)
    ! has splash || edits+=(+splash)
    ! has console=serial0,115200 || edits+=(+console=serial0,115200)
    if [ ${#edits[@]} -gt 0 ]; then
        # "+console=serial0" would replace every console= word: put ours in front.
        restore_cmdline() {
            local line e
            line=$(tr -d '\r\n')
            for e in "${edits[@]}"; do
                case $e in
                    -*) line=$(cmdline_edit "$e" <<<"$line") ;;
                    +*) [[ " $line " == *" ${e#+} "* ]] || line="${e#+} $line" ;;
                esac
            done
            printf '%s\n' "$line"
        }
        edit_file /boot/firmware/cmdline.txt restore_cmdline
    fi
fi

step "files"
if [ "$DRY_RUN" = 1 ]; then
    sed 's/^/would remove: /' "$MANIFEST"
else
    mapfile -t files <"$MANIFEST"
    for f in "${files[@]}"; do unput "$f"; done
fi
# System files we edited in place.
for f in /etc/avahi/avahi-daemon.conf /etc/bluetooth/main.conf; do
    if [ -f "$STATE/original$f" ]; then
        run cp -p "$STATE/original$f" "$f"
        say "restored: $f"
    fi
done

run rm -rf --one-file-system -- /var/lib/fordpilink-probe

step "system settings"
if [ -f "$STATE/disabled-units" ]; then
    while read -r u; do run systemctl enable "$u" || true; done <"$STATE/disabled-units"
fi
if [ -f "$STATE/default-target" ]; then run systemctl set-default "$(cat "$STATE/default-target")"; fi
if [ -f "$STATE/cloud-init-disabled" ]; then run rm -f /etc/cloud/cloud-init.disabled; fi
run systemctl daemon-reload
run udevadm control --reload
run systemctl reload NetworkManager || true
run systemctl restart avahi-daemon bluetooth systemd-journald || true
run loginctl disable-linger "$CARLINK_USER" || true
if [ -f "$STATE/original/eeprom.conf" ]; then
    warn "bootloader settings were not changed back; the old ones are in $STATE/original/eeprom.conf"
fi

if [ "$PURGE" = 1 ]; then
    step "settings, keys and data"
    run systemctl stop "user@$(carlink_uid).service" || true
    run userdel "$CARLINK_USER" || true
    # Waydroid may still have Android data mounted below here: never cross mounts.
    run rm -rf --one-file-system -- /etc/carlink /var/lib/carlink /var/cache/carlink-shell
    # The good copies hold sign-ins and keys.
    run rm -rf --one-file-system -- /var/lib/carlink-keep /var/lib/fordpilink-install
else
    if ! pretend; then
        mv -f "$STATE" "$STATE.removed-$(date +%Y%m%d-%H%M%S)"
    fi
    say "kept: /etc/carlink (settings and keys), /var/lib/carlink and the carlink user"
    say "kept: /var/lib/carlink-keep (copies of small files with sign-ins, keys, pairings and Wi-Fi networks)"
fi
say "Done. Reboot to finish: sudo reboot"
