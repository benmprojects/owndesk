# One-time setup for signed releases built by GitHub Actions.
#
#   pwsh tools/setup-release.ps1
#
# It makes the two signing keys, commits the public update key, and puts the
# three secrets into the GitHub repository with the `gh` CLI. Run it once, from
# the repository root, signed in to gh (`gh auth login`). Keep the private key
# files it leaves in a safe, offline place and then delete them from this PC.
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot -Parent)
$keys = Join-Path ([IO.Path]::GetTempPath()) "owndesk-release-keys"
New-Item -ItemType Directory -Force $keys | Out-Null

# 1. The update signing key (signs the update description the apps check).
$updateKey = Join-Path $keys 'owndesk-update.pem'
$existingKey = (Get-Content client/src-tauri/update-key.txt -Raw -ErrorAction SilentlyContinue)
if ($existingKey -and $existingKey.Trim()) {
    Write-Host 'update-key.txt already has a key; keeping it.' -ForegroundColor Yellow
} else {
    node tools/update-key.mjs $updateKey
}

# 2. The Android signing keystore (signs the APK; alias "owndesk").
$jks = Join-Path $keys 'owndesk-release.jks'
$password = -join ((1..24) | ForEach-Object { [char[]]([char]'a'..[char]'z' + [char]'0'..[char]'9') | Get-Random })
$keytool = Join-Path $env:JAVA_HOME 'bin\keytool.exe'
if (-not (Test-Path $keytool)) { $keytool = 'keytool' }
& $keytool -genkeypair -v -keystore $jks -alias owndesk -keyalg RSA -keysize 2048 -validity 10000 `
    -storepass $password -keypass $password -dname 'CN=OwnDesk'

# 3. Put the secrets into the repository.
if (Test-Path $updateKey) { gh secret set UPDATE_SIGNING_KEY --body (Get-Content $updateKey -Raw) }
gh secret set ANDROID_KEYSTORE_B64 --body ([Convert]::ToBase64String([IO.File]::ReadAllBytes($jks)))
gh secret set ANDROID_KEYSTORE_PASSWORD --body $password

Write-Host ''
Write-Host 'Done. Now:' -ForegroundColor Green
Write-Host '  1. git add client/src-tauri/update-key.txt && git commit -m "Add update signing key"'
Write-Host "  2. Copy the files in $keys and the password somewhere safe and offline, then delete that folder."
Write-Host "     Android keystore password: $password"
Write-Host '  3. Release with:  git tag v0.2.0 ; git push origin v0.2.0'
