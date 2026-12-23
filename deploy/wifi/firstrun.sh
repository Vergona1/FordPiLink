#!/bin/sh
# Runs once on the Pi as root, straight from the SD card's boot partition, via
# "systemd.run=" on the kernel command line (prepare-sdcard.ps1 sets that up).
# It does not depend on cloud-init or on any network. When it finishes it
# removes itself from cmdline.txt and the Pi reboots into normal operation.

B=/boot/firmware/fordpilink
[ -d "$B" ] || B=/boot/fordpilink
CMDLINE="$(dirname "$B")/cmdline.txt"
LOG="$B/firstrun.log"
exec >"$LOG" 2>&1
set -x
date

HOST=fordpilink
PIUSER=pi
COUNTRY=US
[ -f "$B/env" ] && . "$B/env"

# Hostname
echo "$HOST" >/etc/hostname
if grep -q '^127\.0\.1\.1' /etc/hosts; then
    sed -i "s/^127\.0\.1\.1.*/127.0.1.1\t$HOST/" /etc/hosts
else
    printf '127.0.1.1\t%s\n' "$HOST" >>/etc/hosts
fi
hostname "$HOST" || true

# User with key-only SSH and passwordless sudo
if ! id "$PIUSER" >/dev/null 2>&1; then
    useradd -m -s /bin/bash -c "FordPiLink" "$PIUSER"
fi
passwd -l "$PIUSER" || true
for g in adm dialout cdrom sudo audio video plugdev games users input render netdev gpio i2c spi bluetooth; do
    getent group "$g" >/dev/null 2>&1 && usermod -aG "$g" "$PIUSER"
done
echo "$PIUSER ALL=(ALL) NOPASSWD:ALL" >/etc/sudoers.d/010_fordpilink
chmod 440 /etc/sudoers.d/010_fordpilink
HOME_DIR=$(getent passwd "$PIUSER" | cut -d: -f6)
if [ -f "$B/authorized_key" ]; then
    install -d -m 700 -o "$PIUSER" -g "$PIUSER" "$HOME_DIR/.ssh"
    touch "$HOME_DIR/.ssh/authorized_keys"
    grep -qxF "$(cat "$B/authorized_key")" "$HOME_DIR/.ssh/authorized_keys" ||
        cat "$B/authorized_key" >>"$HOME_DIR/.ssh/authorized_keys"
    chown "$PIUSER:$PIUSER" "$HOME_DIR/.ssh/authorized_keys"
    chmod 600 "$HOME_DIR/.ssh/authorized_keys"
fi
systemctl enable ssh || true
# Stop the desktop first-boot wizard from waiting for a user to be created.
systemctl disable userconfig 2>/dev/null || true

# Wi-Fi networks
if ls "$B"/wifi/*.nmconnection >/dev/null 2>&1; then
    install -d -m 755 /etc/NetworkManager/system-connections
    for f in "$B"/wifi/*.nmconnection; do
        install -o root -g root -m 600 "$f" /etc/NetworkManager/system-connections/
    done
fi
raspi-config nonint do_wifi_country "$COUNTRY" || true
rfkill unblock wifi || true
# Make the unblock survive reboots.
for f in /var/lib/systemd/rfkill/*:wlan; do [ -e "$f" ] && echo 0 >"$f"; done

# Status report written to the boot partition on every boot (readable from
# Windows as fordpilink\diag.txt): 1, 4 and 9 minutes after start.
cat >/usr/local/sbin/fordpilink-diag.sh <<'EOF'
#!/bin/sh
B=/boot/firmware/fordpilink
[ -d "$B" ] || exit 0
for t in 60 180 300; do
    sleep $t
    {
        echo "=== $(date) uptime $(cut -d. -f1 /proc/uptime)s ==="
        hostname
        cloud-init status --long 2>&1 | head -20
        rfkill list 2>&1
        nmcli -t -f DEVICE,TYPE,STATE,CONNECTION device 2>&1
        nmcli -t -f NAME,TYPE,AUTOCONNECT connection show 2>&1 | head -60
        nmcli -t -f IN-USE,SSID,CHAN,SIGNAL,SECURITY device wifi list 2>&1 | head -30
        ip -brief addr 2>&1
        ping -c1 -W3 1.1.1.1 2>&1 | tail -2
        curl -sS -m 8 -o /dev/null -w 'https check: %{http_code}\n' https://pkgs.tailscale.com/ 2>&1
        systemctl is-active ssh tailscaled 2>&1
        tailscale status 2>&1 | head -5
        journalctl -b -u fordpilink-tailscale --no-pager -n 40 2>&1
        journalctl -b -u NetworkManager --no-pager -n 80 2>&1
        journalctl -b -u wpa_supplicant --no-pager -n 40 2>&1
        dmesg 2>/dev/null | grep -i -E 'brcmf|voltage|usb.*over' | tail -20
    } >"$B/diag.txt" 2>&1
    sync
done
EOF
chmod 755 /usr/local/sbin/fordpilink-diag.sh
cat >/etc/systemd/system/fordpilink-diag.service <<'EOF'
[Unit]
Description=FordPiLink status report to the boot partition
After=multi-user.target

[Service]
Type=simple
ExecStart=/usr/local/sbin/fordpilink-diag.sh

[Install]
WantedBy=multi-user.target
EOF
systemctl enable fordpilink-diag.service || true

# Tailscale: installed and joined on the first boot that has internet.
cat >/usr/local/sbin/fordpilink-tailscale.sh <<'EOF'
#!/bin/sh
B=/boot/firmware/fordpilink
i=0
while [ $i -lt 720 ]; do
    curl -fsS -m 10 -o /dev/null https://pkgs.tailscale.com/ && break
    i=$((i + 1))
    sleep 5
done
command -v tailscale >/dev/null 2>&1 || curl -fsSL https://tailscale.com/install.sh | sh
systemctl enable --now tailscaled
if tailscale status >/dev/null 2>&1; then
    exit 0
fi
[ -f "$B/tskey" ] || { echo "no auth key on the card"; exit 1; }
if tailscale up --auth-key="$(cat "$B/tskey")" --ssh --hostname="$(hostname)"; then
    rm -f "$B/tskey"
    sync
fi
EOF
chmod 700 /usr/local/sbin/fordpilink-tailscale.sh
cat >/etc/systemd/system/fordpilink-tailscale.service <<'EOF'
[Unit]
Description=FordPiLink Tailscale install and join
After=network.target

[Service]
Type=oneshot
ExecStart=/usr/local/sbin/fordpilink-tailscale.sh
TimeoutStartSec=0

[Install]
WantedBy=multi-user.target
EOF
if [ -f "$B/tskey" ]; then
    systemctl enable fordpilink-tailscale.service || true
fi

# Remove this one-shot from the kernel command line so the next boot is normal.
sed -i 's| systemd\.run=[^ ]*||; s| systemd\.run_success_action=[^ ]*||; s| systemd\.run_failure_action=[^ ]*||; s| systemd\.unit=kernel-command-line\.target||' "$CMDLINE"
cat "$CMDLINE"
echo "firstrun finished"
sync
exit 0
