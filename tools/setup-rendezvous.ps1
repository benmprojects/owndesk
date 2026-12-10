# Deploys your own OwnDesk rendezvous server to your Cloudflare account, so
# your devices can reach your hosts from other networks without Tailscale.
#
#   pwsh tools/setup-rendezvous.ps1            first time
#   pwsh tools/setup-rendezvous.ps1 -Relay     also set the TURN relay key
#   pwsh tools/setup-rendezvous.ps1 -NewKey    replace the server key
#
# It needs Node.js and a Cloudflare account (the free plan is enough), and
# signs you in to Cloudflare in the browser. Nothing is written to this
# repository: the key lives only in Cloudflare and on your hosts and devices.
# See rendezvous/README.md for what the server can and cannot see.
param(
    # Ask for a Cloudflare TURN key (dashboard: Realtime > TURN Server) so video
    # can be relayed when two networks won't connect directly. Metered.
    [switch]$Relay,
    # Make a new server key even if the server already has one.
    [switch]$NewKey
)
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path (Split-Path $PSScriptRoot -Parent) 'rendezvous')
$env:WRANGLER_SEND_METRICS = 'false'

if (-not (Get-Command node -ErrorAction SilentlyContinue)) { throw 'Node.js is needed (https://nodejs.org).' }
Write-Host 'Installing the Cloudflare tool (wrangler) into rendezvous\node_modules...' -ForegroundColor Cyan
npm install --no-audit --no-fund | Out-Null
if ($LASTEXITCODE) { throw 'npm install failed.' }

# 1. Sign in (opens the browser the first time).
npx wrangler whoami 2>&1 | Out-Null
if ($LASTEXITCODE) {
    Write-Host 'Sign in to Cloudflare in the browser window that opens...' -ForegroundColor Cyan
    npx wrangler login
    if ($LASTEXITCODE) { throw 'Could not sign in to Cloudflare.' }
}

# 2. Deploy. (The first time, Cloudflare asks you to choose a workers.dev name.)
Write-Host 'Deploying the rendezvous server...' -ForegroundColor Cyan
$deployed = npx wrangler deploy 2>&1 | ForEach-Object { "$_" }
$deployed | Write-Host
if ($LASTEXITCODE) { throw 'The deploy failed (see above).' }
$url = ($deployed | Select-String -Pattern 'https://[a-z0-9.-]+\.workers\.dev' | Select-Object -First 1).Matches.Value
if (-not $url) { throw "Deployed, but could not find the server's address in the output above." }

# 3. Secrets: the server key, and the TURN key if asked for. They go to
#    Cloudflare through a temporary file that is deleted straight away.
$existing = (npx wrangler secret list 2>$null | Out-String)
$hasKey = $existing -match '"OWNDESK_KEY"'
$secrets = @{}
$key = $null
if ($NewKey -or -not $hasKey) {
    $bytes = [byte[]]::new(32)
    [Security.Cryptography.RandomNumberGenerator]::Fill($bytes)
    $key = [Convert]::ToBase64String($bytes).TrimEnd('=').Replace('+', '-').Replace('/', '_')
    $secrets.OWNDESK_KEY = $key
}
if ($Relay) {
    Write-Host ''
    Write-Host 'The TURN relay: in the Cloudflare dashboard open Realtime > TURN Server and create a key.' -ForegroundColor Cyan
    Write-Host 'It is a metered service; check the pricing there first.'
    $id = (Read-Host 'TURN key ID (Enter to skip)').Trim()
    if ($id) {
        $secret = (Read-Host 'TURN key secret (API token)').Trim()
        if (-not $secret) { throw 'The TURN key needs both the ID and the secret.' }
        $secrets.TURN_KEY_ID = $id
        $secrets.TURN_KEY_API_TOKEN = $secret
    }
}
if ($secrets.Count) {
    $file = Join-Path ([IO.Path]::GetTempPath()) "owndesk-rv-$([Guid]::NewGuid().ToString('N')).json"
    try {
        $secrets | ConvertTo-Json | Set-Content $file -NoNewline
        npx wrangler secret bulk $file
        if ($LASTEXITCODE) { throw 'Could not store the secrets in Cloudflare.' }
    } finally {
        Remove-Item $file -ErrorAction SilentlyContinue
    }
}

# 4. Check the deployed server end to end (only possible when this run made
#    the key: Cloudflare never shows a stored secret again).
if ($key) {
    Write-Host 'Checking the deployed server (a new workers.dev address can take a few minutes to come up)...' -ForegroundColor Cyan
    $env:OWNDESK_RV = $url
    $env:OWNDESK_KEY = $key
    $checked = $false
    foreach ($try in 1..15) {
        $result = node test.mjs 2>&1 | ForEach-Object { "$_" }
        if ($LASTEXITCODE -eq 0) { $checked = $true; break }
        Start-Sleep -Seconds 20
    }
    $result | Write-Host
    Remove-Item Env:OWNDESK_RV, Env:OWNDESK_KEY
    if (-not $checked) {
        Write-Host 'The check did not pass (see above). The server is deployed; try `node test.mjs` in the rendezvous folder later,' -ForegroundColor Yellow
        Write-Host 'with OWNDESK_RV and OWNDESK_KEY set to the address and key below.' -ForegroundColor Yellow
    }
}

Write-Host ''
Write-Host "Your rendezvous server: $url" -ForegroundColor Green
if ($key) {
    Write-Host "Server key:             $key" -ForegroundColor Green
    Write-Host ''
    Write-Host 'Keep the key somewhere safe; Cloudflare will not show it again.'
    Write-Host 'On each PC host, in an administrator PowerShell:'
    Write-Host ''
    Write-Host "  & `"C:\Program Files\OwnDesk\owndesk.exe`" rendezvous set $url $key"
    Write-Host ''
    Write-Host 'On a phone host: This phone > Away from home.'
    Write-Host 'Paired devices pick the server up the next time they connect directly.'
} else {
    Write-Host 'The server key was already set and is unchanged (use -NewKey to replace it).'
}
