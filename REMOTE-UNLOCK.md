# Reaching the lock screen

Installed as a service, OwnDesk can show and control a PC's **lock screen**,
so you can sign in remotely by typing your own password, the way TeamViewer
and AnyDesk do it.

## The one rule it is built on

**You type your own password, live, from the viewer.** OwnDesk never stores,
captures or replays a password, and never types one for you. It passes on
your live keystrokes, nothing more. The clipboard is paused while the PC is
at the lock or sign-in screen, so a password can't be pasted there either.

## Why a service is needed

A normal program running in your signed-in session cannot see or control the
Windows lock screen. Windows puts the lock screen on a separate **secure
desktop** and walls it off from everything in your session; that wall is what
stops malware watching you sign in.

The only supported way across it is a component running as **LocalSystem**, so
OwnDesk installs a small Windows service (LocalSystem, starts with Windows).
The service does no capturing itself. It keeps two helpers running in the
console session:

```
Service (LocalSystem)
 ├─ launches ─> Desktop helper (LocalSystem, console session)
 │               captures the current desktop with DXGI, lock screen included,
 │               serves the app on port 8080, signs devices in,
 │               relays live mouse and keys to the current desktop
 └─ launches ─> Window helper (as the signed-in person, localhost only)
                 streams single app windows, the app library, clipboard and
                 files, so these happen as that person and not as LocalSystem
```

The helpers share a random internal key made when the service starts. Devices
never see it; they sign in to the desktop helper with their own keys.

## Install, update, remove

In an administrator PowerShell, from the project folder after building:

```powershell
.\deploy-service.ps1            # install, and pair your first device
.\deploy-service.ps1 -NoPair    # update; paired devices are kept
& "C:\Program Files\OwnDesk\owndesk.exe" uninstall-service
```

Devices paired with `--unattended` can connect, and reach the lock screen,
without anyone at the PC allowing it. Give that only to your own devices.

## Testing safely

If you change the service or the input code, test on a **spare PC or a VM that
you have another way into** (a keyboard at the machine, or Windows Remote
Desktop) before installing on a PC that matters. A bug in the input relay
while the PC is locked could otherwise shut you out.

1. Install the service on the test PC.
2. From another device, connect to the full desktop and check you can see it
   and move the mouse while signed in.
3. Lock the test PC (Win+L), then from the app click the password box, type
   your password, and sign in.
4. If anything misbehaves, sign in at the machine or over Remote Desktop and
   uninstall the service.
