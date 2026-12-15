# Installs (or updates) the OwnDesk service from the latest release build.
# Run in an ADMINISTRATOR PowerShell, in this folder:  .\deploy-service.ps1
#
# The service runs as LocalSystem, so its exe lives in Program Files, where
# only administrators can replace it. (Running it from target\release would let
# any program running as you swap the exe and gain SYSTEM rights.)

# Add -NoPair when updating: paired devices are kept, so no new QR code is needed.
param([switch]$NoPair)
$ErrorActionPreference = 'Stop'
# A clone of the repository has it under target\release; the release's host
# zip has it beside this script.
$build = Join-Path $PSScriptRoot 'target\release\owndesk.exe'
if (-not (Test-Path $build)) { $build = Join-Path $PSScriptRoot 'owndesk.exe' }
$dir = 'C:\Program Files\OwnDesk'
$exe = Join-Path $dir 'owndesk.exe'

if (-not ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole('Administrators')) {
    throw 'Run this in an administrator PowerShell.'
}
if (-not (Test-Path $build)) { throw "No owndesk.exe beside this script or in target\release (run cargo build --release)." }

# Builds before the rename were called "appstream": move that install across,
# keeping its certificate and paired devices.
if (Get-Service appstream -ErrorAction SilentlyContinue) {
    Write-Host 'Removing the old "appstream" service...'
    $old = 'C:\Program Files\appstream\appstream.exe'
    if (Test-Path $old) { & $old uninstall-service } else { sc.exe stop appstream | Out-Null; sc.exe delete appstream | Out-Null }
    Start-Sleep -Seconds 2
}
$oldData = Join-Path $env:ProgramData 'appstream'
$newData = Join-Path $env:ProgramData 'owndesk'
if ((Test-Path $oldData) -and -not (Test-Path $newData)) {
    Move-Item $oldData $newData
    Write-Host "Moved the old data (certificate and paired devices) to $newData"
}
if (Test-Path 'C:\Program Files\appstream') { Remove-Item 'C:\Program Files\appstream' -Recurse -Force -ErrorAction SilentlyContinue }
netsh advfirewall firewall delete rule name=appstream 2>&1 | Out-Null

if (Get-Service owndesk -ErrorAction SilentlyContinue) {
    Write-Host 'Removing the current service...'
    & $build uninstall-service
    Start-Sleep -Seconds 2
}

New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item $build $exe -Force
Write-Host "Copied to $exe"

& $exe install-service
if ($LASTEXITCODE -ne 0) { throw 'install-service failed (see above).' }
# A host deployed by hand is not the app's to update: without this, a host that
# was turned on from the app's "This PC" page would swap this build back for
# the one the app shipped with.
Remove-Item (Join-Path $env:ProgramData 'owndesk\managed-by-app') -ErrorAction SilentlyContinue

if ($NoPair) { Write-Host 'Updated. Paired devices are unchanged.'; return }
Write-Host ''
Write-Host 'Pair your own device now (unattended: no one needs to accept, works at the lock screen):'
& $exe pair --unattended
Write-Host ''
Write-Host "To pair more devices later:  & '$exe' pair            (asks the person at the PC each time)"
Write-Host "                             & '$exe' pair --unattended"
Write-Host "To list or remove devices:   & '$exe' devices   /   & '$exe' revoke <name>"
