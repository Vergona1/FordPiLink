# Prepares a freshly imaged (never booted) Raspberry Pi OS SD card for headless
# first boot: hostname "fordpilink", user "pi" with SSH-key-only login, SSH on, and
# every Wi-Fi network saved on this laptop installed with auto-connect.
#
# Run from an ELEVATED PowerShell (needed to read saved Wi-Fi passwords):
#
#   powershell -ExecutionPolicy Bypass -File deploy\wifi\prepare-sdcard.ps1 -Drive D:
#
# Wi-Fi passwords end up inside <Drive>\user-data on the card's boot partition
# (plain base64). Delete that file's write_files section after the first boot
# if the card might leave your hands; deploy\README.md covers it.

param(
    [Parameter(Mandatory = $true)][string]$Drive,
    [string]$Hostname = "fordpilink",
    [string]$User = "pi",
    [string]$WifiCountry = "US",
    [string]$PublicKeyFile = (Join-Path $env:USERPROFILE ".ssh\carlink_pi_ed25519.pub"),
    [string]$WifiDir = (Join-Path $env:USERPROFILE ".carlink\wifi"),
    # Join the Pi to your Tailscale network on boot. You are prompted for a
    # Tailscale auth key (admin console > Settings > Keys); it is not echoed.
    [switch]$Tailscale
)

$ErrorActionPreference = "Stop"
$Drive = $Drive.TrimEnd('\')
$userData = Join-Path "$Drive\" "user-data"

if (-not (Test-Path (Join-Path "$Drive\" "config.txt")) -or -not (Test-Path $userData)) {
    throw "$Drive does not look like a Raspberry Pi OS boot partition with cloud-init (config.txt and user-data expected)."
}
if (-not (Test-Path $PublicKeyFile)) { throw "SSH public key not found: $PublicKeyFile" }
$pub = (Get-Content -LiteralPath $PublicKeyFile -Raw).Trim()

# Export this laptop's Wi-Fi networks (passwords are never printed).

$nl = "`n"
$y = "#cloud-config$nl"
$y += "hostname: $Hostname$nl"
$y += "manage_etc_hosts: true$nl"
$y += "users:$nl"
$y += "  - name: $User$nl"
$y += "    gecos: FordPiLink$nl"
$y += "    groups: [adm, dialout, cdrom, sudo, audio, video, plugdev, games, users, input, render, netdev, gpio, i2c, spi, bluetooth]$nl"
$y += "    shell: /bin/bash$nl"
$y += "    lock_passwd: true$nl"
$y += "    sudo: `"ALL=(ALL) NOPASSWD:ALL`"$nl"
$y += "    ssh_authorized_keys:$nl"
$y += "      - $pub$nl"
$y += "ssh_pwauth: false$nl"

$tsScript = $null
if ($Tailscale) {
    $secure = Read-Host -AsSecureString "Paste the Tailscale auth key (starts with tskey-auth-)"
    $bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure)
    try { $tsKey = [Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr).Trim() }
    finally { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr) }
    if ($tsKey -notmatch "^tskey-[A-Za-z0-9_-]+$") { throw "That does not look like a Tailscale auth key." }
    # Runs on the Pi at boot: waits for internet, installs Tailscale, joins the
    # tailnet with Tailscale SSH enabled, then deletes itself (and the key).
    $tsScript = "#!/bin/sh$nl" +
        "for i in `$(seq 1 240); do curl -fsS -o /dev/null https://pkgs.tailscale.com/ && break; sleep 5; done$nl" +
        "command -v tailscale >/dev/null 2>&1 || curl -fsSL https://tailscale.com/install.sh | sh$nl" +
        "systemctl enable --now tailscaled$nl" +
        "tailscale up --auth-key='$tsKey' --ssh --hostname=$Hostname && rm -f /usr/local/sbin/tailscale-bootstrap.sh$nl"
}

# Diagnostics: the Pi writes a status report onto the card's boot partition
# (readable from Windows as fordpilink-diag.txt) 1, 4 and 9 minutes after boot,
# so a Pi that never shows up on the network can still be diagnosed.
$diagScript = "#!/bin/sh$nl" +
    "for t in 60 180 300; do$nl" +
    "  sleep `$t$nl" +
    "  {$nl" +
    "    echo `"=== `$(date) uptime `$(cut -d. -f1 /proc/uptime)s ===`"$nl" +
    "    hostname; cloud-init status --long 2>&1 | head -20$nl" +
    "    rfkill list 2>&1; nmcli -t -f DEVICE,TYPE,STATE,CONNECTION device 2>&1$nl" +
    "    nmcli -t -f NAME,TYPE,AUTOCONNECT connection show 2>&1 | head -40$nl" +
    "    nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY device wifi list 2>&1 | head -20$nl" +
    "    ip -brief addr 2>&1; ping -c1 -W3 1.1.1.1 2>&1 | tail -2$nl" +
    "    systemctl is-active ssh tailscaled 2>&1; tailscale status 2>&1 | head -5$nl" +
    "    journalctl -u tailscale-bootstrap --no-pager -n 30 2>&1$nl" +
    "    journalctl -u NetworkManager --no-pager -n 40 2>&1$nl" +
    "    grep -i -E `"warn|error|fail`" /var/log/cloud-init.log 2>/dev/null | tail -30$nl" +
    "  } > /boot/firmware/fordpilink-diag.txt 2>&1$nl" +
    "  sync$nl" +
    "done$nl"

Get-ChildItem $WifiDir -Filter *.nmconnection -ErrorAction SilentlyContinue | Remove-Item -Force
& (Join-Path $PSScriptRoot "export-wifi.ps1") -OutDir $WifiDir
$files = @(Get-ChildItem $WifiDir -Filter *.nmconnection -ErrorAction SilentlyContinue)
if ($true) {
    $y += "write_files:$nl"
    $y += "  - path: /usr/local/sbin/fordpilink-diag.sh$nl"
    $y += "    owner: root:root$nl"
    $y += "    permissions: '0755'$nl"
    $y += "    encoding: b64$nl"
    $y += "    content: $([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($diagScript)))$nl"
    if ($tsScript) {
        $y += "  - path: /usr/local/sbin/tailscale-bootstrap.sh$nl"
        $y += "    owner: root:root$nl"
        $y += "    permissions: '0700'$nl"
        $y += "    encoding: b64$nl"
        $y += "    content: $([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($tsScript)))$nl"
    }
    foreach ($f in $files) {
        $b64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes($f.FullName))
        $y += "  - path: /etc/NetworkManager/system-connections/$($f.Name)$nl"
        $y += "    owner: root:root$nl"
        $y += "    permissions: '0600'$nl"
        $y += "    encoding: b64$nl"
        $y += "    content: $b64$nl"
    }
}
if ($files.Count -eq 0) {
    Write-Warning "No Wi-Fi networks were exported; the Pi will need Ethernet on first boot."
}

$y += "runcmd:$nl"
$y += "  - [systemd-run, --unit=fordpilink-diag, /usr/local/sbin/fordpilink-diag.sh]$nl"
$y += "  - [raspi-config, nonint, do_wifi_country, $WifiCountry]$nl"
$y += "  - [rfkill, unblock, wifi]$nl"
$y += "  - [nmcli, connection, reload]$nl"
$y += "  - [systemctl, enable, --now, ssh]$nl"
if ($tsScript) {
    $y += "  - [systemd-run, --unit=tailscale-bootstrap, /usr/local/sbin/tailscale-bootstrap.sh]$nl"
}

# Give this configuration a new instance id so it is applied even if the card
# has already been booted once.
$metaData = Join-Path "$Drive\" "meta-data"
$stamp = (Get-Date).ToString("yyyyMMddHHmmss")
$meta = if (Test-Path $metaData) { Get-Content -LiteralPath $metaData -Raw } else { "dsmode: local$nl" }
if ($meta -match "(?m)^instance_id:.*$") { $meta = $meta -replace "(?m)^instance_id:.*$", "instance_id: rpios-image-$stamp" }
else { $meta = $meta.TrimEnd() + "$nl" + "instance_id: rpios-image-$stamp$nl" }
[IO.File]::WriteAllText($metaData, ($meta -replace "`r`n", "$nl"), (New-Object System.Text.UTF8Encoding($false)))

$backup = "$userData.orig"
if (-not (Test-Path $backup)) { Copy-Item -LiteralPath $userData -Destination $backup }
[IO.File]::WriteAllText($userData, $y, (New-Object System.Text.UTF8Encoding($false)))

# Second, cloud-init-independent path: a one-shot script on the boot partition
# that the Pi runs as root on its next boot (systemd.run= on the kernel command
# line), then removes itself and reboots.
$bl = Join-Path "$Drive\" "fordpilink"
$enc = New-Object System.Text.UTF8Encoding($false)
if (Test-Path $bl) { Remove-Item -Recurse -Force $bl }
New-Item -ItemType Directory -Force (Join-Path $bl "wifi") | Out-Null
$fr = (Get-Content -LiteralPath (Join-Path $PSScriptRoot "firstrun.sh") -Raw) -replace "`r`n", "$nl"
[IO.File]::WriteAllText((Join-Path $bl "firstrun.sh"), $fr, $enc)
[IO.File]::WriteAllText((Join-Path $bl "env"), "HOST=$Hostname$nl" + "PIUSER=$User$nl" + "COUNTRY=$WifiCountry$nl", $enc)
[IO.File]::WriteAllText((Join-Path $bl "authorized_key"), "$pub$nl", $enc)
if ($Tailscale) { [IO.File]::WriteAllText((Join-Path $bl "tskey"), "$tsKey$nl", $enc) }
foreach ($f in $files) { Copy-Item -LiteralPath $f.FullName -Destination (Join-Path $bl "wifi") }

$cmdlineFile = Join-Path "$Drive\" "cmdline.txt"
$cmd = (Get-Content -LiteralPath $cmdlineFile -Raw).Trim()
$cmd = $cmd -replace " systemd\.run=\S+", "" -replace " systemd\.run_success_action=\S+", "" -replace " systemd\.run_failure_action=\S+", "" -replace " systemd\.unit=kernel-command-line\.target", ""
$cmd += " systemd.run=/boot/firmware/fordpilink/firstrun.sh systemd.run_success_action=reboot systemd.run_failure_action=reboot systemd.unit=kernel-command-line.target"
[IO.File]::WriteAllText($cmdlineFile, "$cmd$nl", $enc)

Write-Host "SD card $Drive prepared: host '$Hostname', user '$User', SSH key login, $($files.Count) Wi-Fi network(s)."
Write-Host "Eject the card, put it in the Pi and power it up. First boot takes a few minutes."
