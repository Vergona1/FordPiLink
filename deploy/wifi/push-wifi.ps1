# Copies the exported Wi-Fi profiles to the Raspberry Pi over SSH and installs
# them into NetworkManager (root-owned, mode 600), then reloads NetworkManager.
#
#   powershell -ExecutionPolicy Bypass -File deploy\wifi\push-wifi.ps1 -PiHost pi@fordpilink.local

param(
    [Parameter(Mandatory = $true)][string]$PiHost,
    [string]$SrcDir = (Join-Path $env:USERPROFILE ".carlink\wifi"),
    [string]$KeyFile = (Join-Path $env:USERPROFILE ".ssh\carlink_pi_ed25519")
)

$ErrorActionPreference = "Stop"

$files = @(Get-ChildItem $SrcDir -Filter *.nmconnection)
if ($files.Count -eq 0) { throw "No .nmconnection files in $SrcDir. Run export-wifi.ps1 first." }

$remoteTmp = "/tmp/carlink-wifi"
& ssh -i $KeyFile $PiHost "rm -rf $remoteTmp && mkdir -m 700 $remoteTmp"
if ($LASTEXITCODE -ne 0) { throw "ssh failed" }

& scp -i $KeyFile -q ($files | ForEach-Object { $_.FullName }) "${PiHost}:$remoteTmp/"
if ($LASTEXITCODE -ne 0) { throw "scp failed" }

$install = "sudo install -o root -g root -m 600 -t /etc/NetworkManager/system-connections $remoteTmp/*.nmconnection" +
           " && rm -rf $remoteTmp && sudo nmcli connection reload && nmcli -t -f NAME,TYPE connection show | grep -c wireless"
& ssh -i $KeyFile $PiHost $install
if ($LASTEXITCODE -ne 0) { throw "install on the Pi failed" }

Write-Host "Installed $($files.Count) network(s) on $PiHost."
