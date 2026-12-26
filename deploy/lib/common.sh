# shellcheck shell=bash
# Shared by install.sh, uninstall.sh and waydroid-setup.sh.
# FPL_DESTDIR (tests only) redirects every written file below another directory
# and turns every system command into a printed line.

DEST=${FPL_DESTDIR:-}
STATE=$DEST/var/lib/fordpilink-install
MANIFEST=$STATE/manifest
OPTIONS=$STATE/options
CARLINK_USER=carlink
CARLINK_HOME=/var/lib/carlink
DRY_RUN=${DRY_RUN:-0}
REBOOT_NEEDED=0
# How much further left Android's window lies while the car shows the small part of
# its screen: half of 1920 - 1334. LEFT_BY in crates/carlink-apps/src/windows.rs.
SMALL_LEFT=293

say()  { printf '%s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die()  { printf 'error: %s\n' "$*" >&2; exit 1; }

# True when system commands must only be printed.
pretend() { [ "$DRY_RUN" = 1 ] || [ -n "$DEST" ]; }

run() {
    if pretend; then
        printf 'would run:'; printf ' %q' "$@"; printf '\n'
    else
        "$@"
    fi
}

need_root() {
    if ! pretend && [ "$(id -u)" != 0 ]; then die "run this with sudo"; fi
}

carlink_uid() {
    if [ -n "$DEST" ]; then echo 990; return; fi
    id -u "$CARLINK_USER" 2>/dev/null && return
    if [ "$DRY_RUN" = 1 ]; then echo UID; return; fi
    die "the carlink user does not exist yet: run the user step first"
}

# option_get <key> / option_set <key> <value>: choices kept between runs, so a
# later run without flags does not silently undo them.
option_get() {
    [ -f "$OPTIONS" ] || return 0
    awk -v k="$1=" 'index($0, k) == 1 { print substr($0, length(k) + 1); exit }' "$OPTIONS"
}
option_set() {
    [ "$DRY_RUN" = 1 ] && return 0
    mkdir -p "$STATE"
    touch "$OPTIONS"
    awk -v k="$1=" 'index($0, k) != 1' "$OPTIONS" >"$OPTIONS.new"
    [ -z "$2" ] || printf '%s=%s\n' "$1" "$2" >>"$OPTIONS.new"
    mv -f "$OPTIONS.new" "$OPTIONS"
}

# Keeps the first version of a file we did not create.
backup_once() { # <path without DEST>
    local src=$DEST$1 dst=$STATE/original$1
    if [ ! -e "$src" ] || [ -e "$dst" ] || [ "$DRY_RUN" = 1 ]; then return 0; fi
    mkdir -p "$(dirname "$dst")"
    cp -p "$src" "$dst"
    say "backup: $1 -> ${dst#"$DEST"}"
}

in_manifest() { [ -f "$MANIFEST" ] && grep -qxF -- "$1" "$MANIFEST"; }

# put <mode> <owner:group> <source> <target>: installs a text file with the
# @UID@, @DOCK@, @HALF_DOCK@ and @SMALL_X@ placeholders filled in.
put() {
    local mode=$1 owner=$2 src=$3 target=$4 tmp uid half=$((${DOCK_WIDTH:-148} / 2))
    [ -f "$src" ] || die "missing in the checkout: $src"
    uid=$(carlink_uid)
    tmp=$(mktemp)
    sed -e 's/\r$//' -e "s/@UID@/$uid/g" -e "s/@DOCK@/${DOCK_WIDTH:-148}/g" \
        -e "s/@HALF_DOCK@/$half/g" -e "s/@SMALL_X@/$((half - SMALL_LEFT))/g" "$src" >"$tmp"
    put_ready "$mode" "$owner" "$tmp" "$target"
    rm -f "$tmp"
}

# as_owner_of <target> <command>...: root never writes below /var/lib/carlink
# itself, because the carlink user could have put a symbolic link there. Such
# files are handled with the rights of that user.
as_owner_of() {
    local target=$1
    shift
    case $target in
        "$CARLINK_HOME"/*)
            if [ -z "$DEST" ]; then runuser -u "$CARLINK_USER" -- "$@"; return; fi ;;
    esac
    "$@"
}

# put_ready: the same for a file whose content is final (also binaries).
put_ready() {
    local mode=$1 owner=$2 src=$3 target=$4 path=$DEST$4
    if [ "$DRY_RUN" = 1 ]; then say "would install: $target ($mode $owner)"; return 0; fi
    # Written next to the target and renamed: a power cut leaves old or new.
    case $target in
        "$CARLINK_HOME"/*)
            # Through stdin, because the source is a private file of root.
            # shellcheck disable=SC2016 # expanded by the inner shell
            as_owner_of "$target" sh -euc '
                mkdir -p "$(dirname "$1")"
                cat >"$1.fpl-new"
                chmod "$2" "$1.fpl-new"
                cmp -s "$1.fpl-new" "$1" || echo "installed: $3"
                sync "$1.fpl-new" 2>/dev/null || :
                mv -f "$1.fpl-new" "$1"' sh "$path" "$mode" "$target" <"$src" ;;
        *)
            if [ -e "$path" ] && ! in_manifest "$target"; then backup_once "$target"; fi
            if ! cmp -s "$src" "$path"; then say "installed: $target"; fi
            mkdir -p "$(dirname "$path")"
            cp "$src" "$path.fpl-new"
            [ -n "$DEST" ] || chown "$owner" "$path.fpl-new"
            chmod "$mode" "$path.fpl-new"
            # Its content first: without this a cut may leave the new name with nothing in it.
            [ -n "$DEST" ] || sync "$path.fpl-new"
            mv -f "$path.fpl-new" "$path" ;;
    esac
    mkdir -p "$STATE"
    in_manifest "$target" || printf '%s\n' "$target" >>"$MANIFEST"
}

# Removes one file of ours and puts back what was there before.
unput() { # <path without DEST>
    local target=$1
    in_manifest "$target" || return 0
    if [ "$DRY_RUN" = 1 ]; then say "would remove: $target"; return 0; fi
    as_owner_of "$target" rm -f -- "$DEST$target" || warn "could not remove $target"
    if [ -e "$STATE/original$target" ]; then
        cp -p "$STATE/original$target" "$DEST$target"
        rm -f "$STATE/original$target"
        say "restored: $target"
    else
        say "removed: $target"
    fi
    grep -vxF -- "$target" "$MANIFEST" >"$MANIFEST.new" || true
    mv -f "$MANIFEST.new" "$MANIFEST"
}

# edit_file <path without DEST> <filter> [args]: filters a system file in place.
# Boot files also get a copy beside them that a PC can read off the SD card.
edit_file() {
    local target=$1 path=$DEST$1 tmp
    shift
    [ -f "$path" ] || { warn "$target does not exist, not edited"; return 0; }
    tmp=$(mktemp)
    "$@" <"$path" >"$tmp"
    if [ ! -s "$tmp" ]; then rm -f "$tmp"; die "refusing to write an empty $target"; fi
    if cmp -s "$tmp" "$path"; then rm -f "$tmp"; return 0; fi
    if [ "$DRY_RUN" = 1 ]; then
        say "would change $target:"
        diff -u "$path" "$tmp" || true
        rm -f "$tmp"
        return 0
    fi
    backup_once "$target"
    cp "$tmp" "$path.fpl-new"
    rm -f "$tmp"
    case $target in
        /boot/*)   # FAT: no owners or modes to keep
            [ -e "$path.fordpilink-orig" ] || cp "$path" "$path.fordpilink-orig"
            REBOOT_NEEDED=1 ;;
        *)
            if [ -z "$DEST" ]; then
                chown --reference="$path" "$path.fpl-new"
                chmod --reference="$path" "$path.fpl-new"
            fi ;;
    esac
    sync
    mv -f "$path.fpl-new" "$path"
    sync
    say "changed: $target"
}

# Writes our block of config.txt from the stored options.
write_config_txt() {
    local lines="dtoverlay=carlink-dwc2"
    if [ "$(option_get TUNING)" = 1 ]; then
        lines+=$'\ncamera_auto_detect=0\ndisplay_auto_detect=0\nforce_eeprom_read=0\ndisable_poe_fan=1\ndtparam=audio=off'
    fi
    if [ "$(option_get NO_HDMI)" = 1 ]; then lines+=$'\ndtoverlay=vc4-kms-v3d,nohdmi\nmax_framebuffers=0'; fi
    if [ -n "$(option_get ARM_FREQ)" ]; then lines+=$'\narm_freq='"$(option_get ARM_FREQ)"; fi
    if [ "$(option_get KERNEL_4K)" = 1 ]; then lines+=$'\nkernel=kernel8.img'; fi
    edit_file /boot/firmware/config.txt config_txt_apply "$lines"
}

# True when the services still run what was there before this install.
old_version_runs() {
    ! pretend && [ "$START" = 0 ] && [ "$REBOOT_NEEDED" = 0 ] && systemctl is-active --quiet carlinkd
}

# cloud-init ends with status 2 after a harmless warning, so its text counts.
cloud_init_done() {
    local state
    state=$(cloud-init status 2>/dev/null || true)
    [[ $state == *'status: done'* ]]
}

# Runs a command as the carlink user inside its own login session.
as_carlink() {
    local uid
    uid=$(carlink_uid)
    run runuser -u "$CARLINK_USER" -- env \
        HOME=/var/lib/carlink XDG_RUNTIME_DIR="/run/user/$uid" \
        DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" \
        WAYLAND_DISPLAY=wayland-carlink XDG_SESSION_TYPE=wayland "$@"
}

# When an Android app was installed or last updated; empty when it is not there,
# "unknown" without an answer. "waydroid app list" leaves out apps without an icon.
android_app_time() { # package
    local text
    text=$(waydroid shell -- pm path android 2>/dev/null) || text=
    if [[ $text != *package:* ]]; then echo unknown; return; fi
    text=$(waydroid shell -- dumpsys package "$1" 2>/dev/null) || text=
    awk '/lastUpdateTime=/ && !n++ { sub(/^[ \t]*/, ""); print }' <<<"$text"
}

# Waits until an app is installed or updated, and says what stands in the way if not.
wait_for_app() { # package time-before seconds
    local now end=$((SECONDS + $3)) hint
    hint="A question of Google Play Protect may still wait on the FordPiLink screen: answer it, then run this again."
    while :; do
        now=$(android_app_time "$1")
        if [ -n "$now" ] && [ "$now" != unknown ] && [ "$now" != "$2" ]; then return 0; fi
        [ "$SECONDS" -lt "$end" ] || break
        sleep 2
    done
    case $now in
        unknown) say "Android does not answer, so it is not known whether the app is there. Wait a minute, then run this again." ;;
        '') say "Android does not have the app yet. $hint" ;;
        *) say "Android still has the app as it was before. $hint" ;;
    esac
    return 1
}
