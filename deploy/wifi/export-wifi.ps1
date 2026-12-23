# Exports every Wi-Fi network saved on this Windows laptop as NetworkManager
# connection files for the Raspberry Pi.
#
# Run from an ELEVATED PowerShell (Run as administrator); Windows only reveals
# saved Wi-Fi passwords to an administrator.
#
#   powershell -ExecutionPolicy Bypass -File deploy\wifi\export-wifi.ps1
#
# Output: %USERPROFILE%\.carlink\wifi\*.nmconnection  (contains passwords in
# plain text; the folder is restricted to your account, keep it out of git).
#
# Every profile is written with autoconnect on and unlimited retries, so the Pi
# joins any of these networks whenever one is in range, and rejoins when it
# disappears and comes back.

param(
    [string]$OutDir = (Join-Path $env:USERPROFILE ".carlink\wifi")
)

$ErrorActionPreference = "Stop"

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Warning "Not running as administrator: passwords will come out encrypted and those networks will be skipped."
}

New-Item -ItemType Directory -Force $OutDir | Out-Null
# Restrict the output folder to the current user.
& icacls $OutDir /inheritance:r /grant:r "$($identity.Name):(OI)(CI)F" | Out-Null

$tmp = Join-Path $env:TEMP ("carlink-wifi-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force $tmp | Out-Null

$written = 0
$skipped = @()
try {
    & netsh wlan export profile key=clear folder="$tmp" | Out-Null

    $utf8 = New-Object System.Text.UTF8Encoding($false)
    foreach ($file in Get-ChildItem $tmp -Filter *.xml) {
        [xml]$xml = Get-Content -LiteralPath $file.FullName -Raw -Encoding UTF8
        $p = $xml.WLANProfile
        $ssidNode = @($p.SSIDConfig.SSID)[0]
        $name = [string]$ssidNode.name
        $hex = [string]$ssidNode.hex
        if (-not $hex) {
            $hex = -join ([Text.Encoding]::UTF8.GetBytes($name) | ForEach-Object { $_.ToString("X2") })
        }
        # NetworkManager accepts the SSID as a list of byte values, which is
        # safe for any characters.
        $ssidBytes = ""
        for ($i = 0; $i -lt $hex.Length; $i += 2) {
            $ssidBytes += [Convert]::ToInt32($hex.Substring($i, 2), 16).ToString() + ";"
        }

        $auth = [string]$p.MSM.security.authEncryption.authentication
        $useOneX = [string]$p.MSM.security.authEncryption.useOneX
        $key = $p.MSM.security.sharedKey
        $hidden = ([string]$p.SSIDConfig.nonBroadcast) -eq "true"

        $security = $null
        if ($useOneX -eq "true" -or $auth -in @("WPA", "WPA2", "WPA3", "WPA3ENT", "WPA3ENT192")) {
            $skipped += "$name (enterprise sign-in, set up by hand)"
            continue
        }
        elseif ($auth -eq "open" -and -not $key) {
            $security = ""
        }
        elseif ($auth -in @("WPAPSK", "WPA2PSK", "WPA3SAE")) {
            if (-not $key -or ([string]$key.protected) -eq "true") {
                $skipped += "$name (password not readable; run as administrator)"
                continue
            }
            $mgmt = if ($auth -eq "WPA3SAE") { "sae" } else { "wpa-psk" }
            $security = "`n[wifi-security]`nkey-mgmt=$mgmt`npsk=$([string]$key.keyMaterial)`n"
        }
        else {
            $skipped += "$name (unsupported security: $auth)"
            continue
        }

        $id = ($name -replace '[\r\n]', ' ')
        $body = "[connection]`nid=$id`nuuid=$([guid]::NewGuid().ToString())`ntype=wifi`n" +
                "autoconnect=true`nautoconnect-retries=0`nautoconnect-priority=0`n`n" +
                "[wifi]`nmode=infrastructure`nssid=$ssidBytes`n" +
                $(if ($hidden) { "hidden=true`n" } else { "" }) +
                $security +
                "`n[ipv4]`nmethod=auto`n`n[ipv6]`nmethod=auto`naddr-gen-mode=default`n"

        $safe = ($name -replace '[^A-Za-z0-9._-]', '_')
        if (-not $safe) { $safe = "network" }
        $target = Join-Path $OutDir ("$safe-" + $hex.Substring(0, [Math]::Min(8, $hex.Length)) + ".nmconnection")
        [IO.File]::WriteAllText($target, $body, $utf8)
        $written++

        # The Pi's Wi-Fi chip often fails WPA3 (SAE). Most WPA3 networks also
        # accept WPA2 with the same password, so add a WPA2 variant that the
        # Pi prefers and keep the WPA3 one as a fallback.
        if ($auth -eq "WPA3SAE") {
            $body2 = $body.Replace("key-mgmt=sae", "key-mgmt=wpa-psk").Replace("id=$id`n", "id=$id (WPA2)`n").Replace("autoconnect-priority=0", "autoconnect-priority=5")
            $body2 = $body2 -replace "uuid=[0-9a-f-]+", ("uuid=" + [guid]::NewGuid().ToString())
            $target2 = $target.Replace(".nmconnection", "-wpa2.nmconnection")
            [IO.File]::WriteAllText($target2, $body2, $utf8)
        }
    }
}
finally {
    # The exported XML holds passwords too; remove it.
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}

Write-Host "Wrote $written network(s) to $OutDir"
if ($skipped.Count -gt 0) {
    Write-Host "Skipped:"
    $skipped | ForEach-Object { Write-Host "  - $_" }
}
Write-Host "Passwords were not printed. Copy the files to the Pi with deploy\wifi\push-wifi.ps1."
