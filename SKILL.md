---
name: owndesk
description: Install, check and troubleshoot OwnDesk, a self-hosted remote desktop for Windows, Android and Linux. Use when asked to set up OwnDesk on a machine, pair a device, check whether a host is reachable, or set up a rendezvous server.
---

# OwnDesk for AI assistants

OwnDesk lets paired devices see and control a Windows PC (one app or the
whole desktop), an Android phone or a Linux computer, directly over the local
network or Tailscale, or through the owner's own rendezvous server. There is
no OwnDesk account or cloud service.

Steps here change who can control a computer. **Ask the person before each
step that installs, pairs, changes permissions or opens the machine to other
networks**, and say what it will do.

## Rules

- Never type, store or repeat a password, a PIN, a pairing code or link, or a
  rendezvous server key in a place other people can read (chat logs, issues,
  files in a repository). Show pairing QR codes to the person; they scan them.
- Installing the service and changing its settings needs administrator
  approval. The person approves the Windows prompt themselves.
- Pair with `--unattended` only for the person's own devices. A device paired
  without it has to be allowed by someone at the PC each time.

## Get the files

Releases: <https://github.com/benmprojects/owndesk/releases/latest>. File
names carry the version, so pick them by pattern:

```powershell
gh release download --repo benmprojects/owndesk --pattern "*.msi"      # Windows app (carries the host)
gh release download --repo benmprojects/owndesk --pattern "*.apk"      # Android app
gh release download --repo benmprojects/owndesk --pattern "*.deb"      # Linux app, Debian and Ubuntu
gh release download --repo benmprojects/owndesk --pattern "*.AppImage" # Linux app, any distribution
gh release download --repo benmprojects/owndesk --pattern "OwnDesk-host_*.zip"  # Windows host only
```

## Windows PC to be controlled

**With the app (preferred):** install the `.msi`, open OwnDesk, choose
**This PC** on the machine list, then **Turn on** (administrator prompt). The
page shows a pairing QR code and manages paired devices.

**Without the app** (a PC that only needs to be controlled): unzip the host
zip (or build a clone of the repository), and in an administrator PowerShell
in that folder:

```powershell
.\deploy-service.ps1            # installs the service, opens the firewall for private and Tailscale networks, shows a pairing QR code
```

Then, as needed (administrator):

```powershell
& "C:\Program Files\OwnDesk\owndesk.exe" pair --unattended   # QR code for the person's own device
& "C:\Program Files\OwnDesk\owndesk.exe" pair                # someone at the PC must allow each connection
& "C:\Program Files\OwnDesk\owndesk.exe" devices
& "C:\Program Files\OwnDesk\owndesk.exe" set <device> clipboard=off files=off
& "C:\Program Files\OwnDesk\owndesk.exe" revoke <device>
```

## Check a Windows host

`owndesk status` needs no administrator rights:

```powershell
& "C:\Program Files\OwnDesk\owndesk.exe" status
```

It says whether the service is installed and running, the addresses to open
in a browser, the paired devices, the rendezvous server and whether it is
connected, and whether devices searching the network can find the PC.

If a device can't connect:

1. `owndesk status`: is the service running, and does it list an address on
   the network the device is on (or a Tailscale address)?
2. The host answers only private (LAN) and Tailscale addresses. A device on
   mobile data needs Tailscale on both ends or a rendezvous server.
3. With Tailscale on a phone, **Block incoming connections** must be off.
4. The Windows Application event log, source `owndesk`, records pairing,
   sign-ins, sessions and refusals.
5. For picture trouble, the viewer's **Link check** explains the connection
   in plain words.

## Android phone to be controlled

Install the `.apk` (not on Google Play). In the app: **This phone > Turn
on**, then turn on OwnDesk's Accessibility service when asked (Android 13 and
later first need **Settings > Apps > OwnDesk > ⋮ > Allow restricted
settings**). **Show pairing code** gives the QR code. The person does each
step on the phone.

## Linux computer

Install the `.deb` (`sudo apt install ./OwnDesk_*_amd64.deb`) or run the
AppImage. The app controls other hosts; **This computer > Turn on** lets it
be controlled while the app is open. See the README's Linux section for what
works on X11 and Wayland.

## Away from home: a rendezvous server

Only if Tailscale isn't an option. It deploys a small Worker to the person's
own Cloudflare account (they sign in in the browser):

```powershell
pwsh tools/setup-rendezvous.ps1
```

It prints the server address and key. On each PC (administrator):
`owndesk rendezvous set <address> <key>`, then `owndesk rendezvous` to check.
Hand the key to the person; don't write it anywhere else.

## More

- [README.md](README.md): what OwnDesk does, security, limits.
- [client/README.md](client/README.md): the apps, the phone host, building.
- [rendezvous/README.md](rendezvous/README.md): the rendezvous server.
