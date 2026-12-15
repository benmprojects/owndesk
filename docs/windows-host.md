# The Windows host

The PC being controlled: installing the service, pairing devices and managing them from the command line.

**The easy way: from the app.** The Windows installer (`.msi`) carries the
host. Install OwnDesk, open **This PC** on the machine list and press **Turn
on**. Nothing listens for connections until you do. The same page shows a
pairing QR code, lists and removes paired devices, changes what each may do,
and sets the [rendezvous server](away-from-home.md).
Each change asks for administrator approval (the Windows prompt), because the
host runs as a service that can reach the lock screen.

A host turned on this way is kept up to date by the app: when the app
updates, the service switches to the new version within half a minute, and if
the app is uninstalled the service removes itself. Paired devices are kept
across updates and across turning it off and on.

**By hand, without the app** (a PC you only want to be controlled, or a build
of your own). Build it (see below), then in an **administrator** PowerShell in
this folder:

```powershell
.\deploy-service.ps1
```

This copies `owndesk.exe` to `C:\Program Files\OwnDesk`, installs the
service, opens the firewall for private and Tailscale networks, and shows a
QR code to pair your first device with unattended access. To update later,
build again and run `.\deploy-service.ps1 -NoPair`; paired devices are kept.
A host installed this way is yours to update: the app leaves it alone (its
This PC page offers to take it over).

Managing devices (administrator PowerShell):

```powershell
& "C:\Program Files\OwnDesk\owndesk.exe" pair                 # asks the person at the PC each time
& "C:\Program Files\OwnDesk\owndesk.exe" pair --unattended    # your own devices
& "C:\Program Files\OwnDesk\owndesk.exe" devices
& "C:\Program Files\OwnDesk\owndesk.exe" set <device> unattended=on clipboard=off
& "C:\Program Files\OwnDesk\owndesk.exe" revoke <device>
```

Without the service, `owndesk.exe` run as yourself streams app windows (not
the lock screen) until you close it.
