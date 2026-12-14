# OwnDesk

Use your own Windows PC's apps from your Android phone or another PC: one
app at a time in its own window, or the whole desktop. And the other way
round: see and control your Android phone from your PC. A Linux computer can
do both as well: use your PCs and phones from it, and be seen and controlled
itself. OwnDesk runs on your
own devices and they talk to each other directly, over your local network or
[Tailscale](https://tailscale.com). There is no OwnDesk cloud service and no
account, and nothing readable ever goes through anyone else's servers.
(The app checks GitHub for its own updates; you can turn that off.)

To reach your devices from other networks without Tailscale, you can deploy
your own small [rendezvous server](#away-from-home-your-own-rendezvous-server)
to a free Cloudflare account. It only passes encrypted data along.

| | Windows | Android | Linux |
|---|---|---|---|
| **Be controlled** (host) | Yes: a service, including the lock screen | Yes: in the app, **This phone** | Yes: in the app, **This computer** (X11 desktops, so far) |
| **Control another device** (app) | Yes: MSI | Yes: APK | Yes: `.deb` and AppImage |

Any modern browser can also view a host, without installing anything.

**Download:** the Windows app (`.msi`), the Android app (`.apk`), the Linux
app (`.deb` or `.AppImage`) and the Windows host (`.zip`) are on the
[Releases](https://github.com/benmprojects/owndesk/releases) page.

- **One app, not the whole screen.** Each app opens in its own window on a
  Windows laptop, with its own taskbar button, and resizing it resizes the
  app on the PC. On a phone, Fit to phone resizes the app to the phone's
  shape, and puts it back afterwards.
- **Or the whole desktop,** any monitor or all of them, including the lock
  screen when installed as a service.
- **Phone workspace:** switch windows with a swipe, start any app from the
  Start menu, and choose touch scroll, trackpad or direct touch.
- **Clipboard and files:** copy on one side and paste on the other (text and
  pictures); drop files on a window to send them, or fetch files copied on
  the PC.
- **Sound:** the whole PC's sound, or just one app's.
- **Link check:** explains the connection in plain words (network, delay,
  lost packets, frame rate, picture quality) and keeps a history per PC.
- **Your Android phone as a host too:** turn on **This phone** in the app and
  your other devices can see and control the phone, unlock it with its PIN
  typed live from the other device, send it files and text, and hear it.
  See [Android](#android) below.
- **Updates itself** from signed releases on this page.

The Windows host runs on Windows 10 (2004 or later) and Windows 11. The
Android app needs Android 7 or later to control a PC; being controlled needs
Android 11 or later, and black-screen mode Android 14 or later. The Linux
app is for 64-bit Intel and AMD computers; see [Linux](#linux) for what it
needs and what it can't do yet.

> OwnDesk is young software. It has been used on a small number of PCs and
> phones. Read the security notes below before installing it on PCs that
> other people use.

## Security

- **Every device has its own key pair** (Ed25519). The PC keeps a list of
  paired devices; there is no shared password. On Windows the key is
  protected with DPAPI; on Android it is sealed with a key in the Android
  Keystore.
- **Pairing is by QR code** (or a pasted link) shown on the PC, with a
  one-time code that expires after 5 minutes. The code includes the PC's
  certificate fingerprint, and the app trusts only that certificate.
- **Each device has its own permissions:** view only or control, clipboard,
  files, and unattended access. Without unattended access, the person at the
  PC is asked to allow each connection (refused after 30 seconds).
- **While connected,** a bar on the PC shows who is connected, with a
  Disconnect button.
- **Everything is logged** to the Windows Application event log (source
  `owndesk`): pairing, sign-in, sessions, permission changes, and every file
  sent or fetched.
- **Network:** the host answers only on private (LAN) and Tailscale
  addresses, and locks out repeated failed sign-ins. Video and sound are
  WebRTC (DTLS-SRTP); everything else is HTTPS pinned to the PC's
  certificate.
- **Finding hosts:** a host answers devices searching the local network (UDP
  port 28080) with its name and certificate fingerprint, so the app can list
  it under **Add a PC** and find it again when its address changes. That
  gives no access: pairing still needs the code, and the app checks the
  certificate before it uses an address. Turn it off on the **This PC** page
  or with `owndesk discovery off`.
- **A browser is weaker than the app.** The app checks the PC's certificate
  itself on every connection. A page in a browser cannot see the certificate
  at all, and the PC's self-signed certificate makes the browser show a
  warning you have to click through whether or not anyone is in the way. So
  someone who controls the network between a browser and the PC could stand
  in the middle of a browser session, and see and type what you do. Use the
  browser viewer only on a network you trust (your own, or Tailscale); the
  viewer page says so. The app is not affected.
- **The PC's key and device list** live in `%ProgramData%\owndesk`, a folder
  that only Administrators and SYSTEM own or can open. The host creates it
  that way, puts right one that isn't, and sets aside (rather than adopts) a
  folder some other account made before the host was installed.
- **A rendezvous server, if you set one up, is not trusted with anything.**
  It joins a device to a host and passes bytes between them. Those bytes are
  the same HTTPS connection, pinned to the host's certificate, so the server
  (and Cloudflare) see only ciphertext and cannot read, change or impersonate
  it; pairing, sign-in, permissions and the log work exactly as they do on
  the local network. Video goes device to device where the networks allow,
  or through Cloudflare's TURN relay if you enable it, encrypted end to end
  either way. What the server does learn: when your devices connect, their
  IP addresses, and how much data passes. Its key keeps other people off
  your Cloudflare account; it is not what protects your PC.
- **Passwords:** OwnDesk never stores or replays them. At the lock screen you
  type your own password, live.
- **On Linux the device's key is a file** (`~/.local/share/owndesk-client/identity.bin`)
  that only your user can read, in a folder only your user can open, the way
  SSH keeps its keys. Linux has no keyring that every desktop provides, so
  the key is not sealed the way it is on Windows (DPAPI) and Android (the
  Keystore): another program running as you, or anyone with root, can read
  it. The same holds for a Linux host's key and device list beside it.
- **A phone as a host** follows the same rules: its own certificate, paired
  devices with their own permissions, an Allow / Deny prompt on the phone for
  devices without unattended access, a notification for as long as it can be
  controlled, and a log of every pairing, sign-in and session in the app.
- **Updates** are accepted only if they are signed with the project's key,
  which is compiled into the app.

See [REMOTE-UNLOCK.md](REMOTE-UNLOCK.md) for how the service reaches the lock
screen.

## Install the host (the PC)

**The easy way: from the app.** The Windows installer (`.msi`) carries the
host. Install OwnDesk, open **This PC** on the machine list and press **Turn
on**. Nothing listens for connections until you do. The same page shows a
pairing QR code, lists and removes paired devices, changes what each may do,
and sets the [rendezvous server](#away-from-home-your-own-rendezvous-server).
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

## Away from home: your own rendezvous server

On the same network, or with Tailscale on both devices, nothing more is
needed. To reach a host from any other network (mobile data, another office)
without Tailscale, deploy the small server in [rendezvous/](rendezvous/) to
your own Cloudflare account. The free plan is enough for personal use.

1. **Deploy it** (needs Node.js; it signs you in to Cloudflare in the
   browser):

   ```powershell
   pwsh tools/setup-rendezvous.ps1
   ```

   It prints the server's address and its key.
2. **Tell each host.** On a PC, in an administrator PowerShell:

   ```powershell
   & "C:\Program Files\OwnDesk\owndesk.exe" rendezvous set https://owndesk-rendezvous.<you>.workers.dev <key>
   & "C:\Program Files\OwnDesk\owndesk.exe" rendezvous      # shows whether it is connected
   ```

   On a phone: **This phone** > **Away from home**. If the phone is paired
   with a PC that already uses the server, one tap copies it across.
3. **Devices need nothing typed in.** A paired device learns the server the
   next time it connects to the host directly, and new pairing codes include
   it. After that, when no direct address answers, the app goes through the
   server and the machine list says "away from its network".

The video still goes straight between the two devices when their networks
allow it. Some networks (most mobile data, some offices) don't; for those the
setup script can add Cloudflare's TURN relay, which is metered on your
account (see [rendezvous/README.md](rendezvous/README.md)). Without the
relay, such a connection fails with a message and Tailscale remains the way
through.

## The app (Windows, Android and Linux)

The app is in [client/](client/): a Tauri 2 app for Windows (MSI), Android
(APK) and Linux (`.deb`, AppImage). Get it from [Releases](https://github.com/benmprojects/owndesk/releases)
or see [client/README.md](client/README.md) to build it. Open it, choose
**Add a PC**, and scan the QR code the PC shows (or paste its link).

## Android

### Install

Download the `.apk` from
[Releases](https://github.com/benmprojects/owndesk/releases) on the phone and
open it. Android asks you to allow installs from your browser or file app the
first time. The app is not on Google Play.

On Android 17 and later, allow **Nearby devices** when the app asks: Android
blocks connections to devices on your own network without it.

### Use your PC from the phone

Choose **Add a PC** and scan the QR code the PC shows. You get a window
switcher at the top, a dock with touch modes (scroll, trackpad, direct touch),
the keyboard, right-click, sound, clipboard and files, and **Fit to phone**,
which reshapes the PC app to the phone's screen and puts it back afterwards.

### Control the phone from your PC (This phone)

1. In the app, open **This phone** and choose **Turn on**. A notification
   shows for as long as it is on, with a Stop button.
2. Turn on OwnDesk's **Accessibility** service (**This phone > Screen and
   touch**). Because the app is installed from outside Google Play, Android
   13 and later first need **Settings > Apps > OwnDesk > ⋮ > Allow restricted
   settings**.
3. Choose **Show pairing code**, tick what the other device may do (control,
   unattended, clipboard, files), and scan the code with OwnDesk on the other
   device (**Add a PC**), or open its link in a browser there.

What you get, and what Android limits:

- **Picture:** about one frame a second with no prompt at all. **Smooth**
  switches to 30 frames a second after Android's own screen-sharing prompt,
  until the phone next locks (Android ends screen sharing on lock).
- **Control:** click to tap, drag to swipe, wheel to scroll, right-click for
  Back, and buttons for Back, Home, Recents and Notifications. Typing goes
  into the focused text field.
- **Unlock:** the lock screen is hidden from every capture, so **Unlock**
  gives you a PIN pad. Each key is pressed on the phone's own PIN entry as
  you press it; the PIN is never stored.
- **Black screen:** covers the phone's own screen in black while you control
  it. The picture is then about one frame a second.
- **Sound** (with Smooth), and **text and files to the phone** (files land in
  Downloads). Android does not let a background app read the clipboard, so
  nothing comes back that way.
- **Reach:** the same network, Tailscale on both devices, or your own
  [rendezvous server](#away-from-home-your-own-rendezvous-server) (**Away
  from home** on the This phone page). In Tailscale on the phone, leave
  **Block incoming connections** off.

### A phone your organisation owns (Company lock)

For phones an organisation issues to its staff and supports remotely. On the
phone, IT pairs its own devices and adds the PCs the phone may use, then
chooses **This phone > Company lock**, ticks what to keep and sets an admin
PIN. Locked:

- The ticked devices can always see and control the phone, unattended. Every
  other device is removed, and nothing new can pair.
- The phone's app keeps only the ticked PCs; adding, renaming and forgetting
  PCs is off.
- The host stays on (the notification has no Stop button) and comes back by
  itself after a restart. Every change on the This phone page, turning it
  off included, needs the admin PIN, which opens the settings for 5 minutes.
  After 5 wrong PINs each further try waits, longer each time.
- OwnDesk becomes a device admin (Android asks once), so Android won't
  uninstall it until that is switched off in Settings.

What it can't do: without a factory reset an app can't be the phone's device
owner, so someone holding the phone can still switch off the Accessibility
service or the device admin and then uninstall OwnDesk. The log records it
and the phone goes offline for IT. Smooth video still needs a tap on
Android's screen-sharing prompt each session; the picture at about one frame
a second, touch and typing need nothing. A full lock, for phones set up from
new or after a reset (OwnDesk as device owner), is planned.

Tell staff what the lock does before you use it: they can see the
notification while the phone can be controlled, and the log of every session
is on the phone.

Details, and how it works, are in
[client/README.md](client/README.md#this-phone-the-phone-as-a-host).

## Linux

### Install

Download the `.deb` (Debian, Ubuntu and their relatives) or the `.AppImage`
(any distribution) from
[Releases](https://github.com/benmprojects/owndesk/releases).

```sh
sudo apt install ./OwnDesk_*_amd64.deb      # brings in the GStreamer plugins it needs
# or
chmod +x OwnDesk_*_x86_64.AppImage && ./OwnDesk_*_x86_64.AppImage
```

The picture is H.264, decoded by GStreamer: the `.deb` depends on the
plugins that does it (`gstreamer1.0-libav` and the base, good and bad sets),
and the AppImage carries them. The app is built on Ubuntu 22.04 and has been
tried on Ubuntu 26.04.

### Use your PCs and phones from Linux

The same as on Windows: **Add a PC**, then paste the pairing link the other
device shows (a computer has no camera to scan with). Each app opens in a
window of its own, or you can open the whole desktop. Sound, copied text
(both ways), files and Link check are there too; copied pictures do not
cross to or from Linux yet.

One thing is different underneath. The web view a Linux app gets (WebKitGTK)
is built without WebRTC on Debian and Ubuntu, so on Linux the app makes the
video connection itself and hands the pictures to the page to decode. Video
is decoded on the processor, because a graphics-card decoder that is present
but does not work shows nothing at all; set `OWNDESK_HARDWARE_DECODE=1`
before starting the app to let GStreamer choose.

### Control the computer from your other devices (This computer)

1. In the app, open **This computer** and choose **Turn on**.
2. Choose **Show pairing code**, tick what the other device may do, and scan
   the code with OwnDesk on the other device, or open its link there.

What you get, and what it can't do yet:

- **Picture:** the desktop you are signed in to, every monitor together, with
  the pointer, at up to 30 frames a second. A screen that is not changing
  sends nothing.
- **Control:** the mouse, the wheel and the keyboard. Keys are pressed by
  their place on the keyboard, as on a PC; text typed on a phone arrives as
  the characters it is, whatever this computer's keyboard layout.
- **Clipboard and files:** text copied on the other device can be pasted
  here, and files sent here land in Downloads. Nothing comes back the other
  way yet.
- **Allow or Deny:** a device paired without unattended access makes a
  dialog appear here, refused if nobody answers in 30 seconds. **Lock when I
  disconnect** locks this session when the other device leaves.
- **X11 only.** On a Wayland desktop an X11 program can't see or work the
  screen, so OwnDesk refuses to turn on there and says why. Choose an Xorg or
  X11 session when you sign in, if your desktop offers one (some recent
  desktops no longer do).
- **While the app is open.** The host runs in the app, as you: it shows what
  you see and nothing else. There is no service, so no lock screen and no
  sign-in screen, and it stops when the app is closed.
- **No sound** from a Linux computer yet, no single app windows (the whole
  desktop only), and no bar on the screen saying who is connected: the
  **This computer** page's log has every sign-in and session.

## Build

Host, on Windows with Rust and Visual Studio 2022 (its C++ tools, and the
CMake it includes, build libopus):

```powershell
cargo build --release
```

`.cargo/config.toml` points the build at Visual Studio's CMake; change the
path if yours is elsewhere.

## Project layout

| Path | What it does |
|---|---|
| `src/main.rs` | HTTPS server, API routes, modes, command line |
| `src/auth.rs`, `src/store.rs`, `src/tls.rs` | Pairing, sign-in, devices and permissions, the certificate |
| `src/rendezvous.rs` | The host's connection to a rendezvous server, and tunnels through it |
| `src/session.rs` | One WebRTC session: video, sound, input, data channel |
| `src/capture.rs`, `src/desktop.rs` | Capturing one window (Windows.Graphics.Capture) or the desktop (DXGI) |
| `src/encoder.rs` | H.264 encoding: the graphics card first, then the processor |
| `src/audio.rs` | Sound: WASAPI loopback (whole PC or one app), Opus |
| `src/input.rs`, `src/appwin.rs` | Input, and resizing and fitting windows |
| `src/library.rs` | The Start menu's apps, and starting them |
| `src/transfer.rs`, `src/clipwin.rs` | Clipboard sync and file transfer |
| `src/service.rs`, `src/consent.rs`, `src/indicator.rs`, `src/audit.rs` | The service, the consent prompt, the session bar, the event log |
| `src/appctl.rs` | Being turned on, managed and kept up to date by the app's This PC page |
| `web/index.html` | The viewer page (built into both the host and the app) |
| `client/src-tauri/src/nativertc.rs` | Linux: the app's own WebRTC peer, for a web view that has none |
| `client/src-tauri/src/phonehost/linuxside.rs` | Linux as a host: the X11 screen, input, clipboard and received files |
| `client/` | The Windows, Android and Linux app (and, in `client/src-tauri/src/phonehost/`, the phone host, which a Linux computer uses too, and which shares `auth.rs`, `store.rs`, `tls.rs`, `rendezvous.rs` and `audit.rs` with the PC host) |
| `rendezvous/` | The optional rendezvous server: a Cloudflare Worker you deploy to your own account |

## Limits

- Hosts are Windows PCs, Android phones and Linux computers with an X11
  desktop. There is no host or app for macOS or iOS (a browser can view from
  them).
- A Linux host shows the whole desktop only, without sound, while the app is
  open; see [Linux](#linux).
- Devices reach each other on the same network, over Tailscale, or through
  a rendezvous server you deploy yourself; there is no shared public one.
  Through the rendezvous server a browser can't be used, only the app.
- A phone's picture is about one frame a second unless Smooth is on, and its
  lock screen can't be shown (Android's rules).
- An app window's own title bar is part of the picture, so it shows twice.
- Store (UWP) apps belong to a Windows helper process, so "just this app's
  sound" may not capture them.
- Folders are copied with the file manager; drag and drop and copy and paste
  still take files only.

## Licence

Apache License 2.0; see [LICENSE](LICENSE) and [NOTICE](NOTICE).

OwnDesk uses many open-source libraries, each under its own licence (listed
in `Cargo.lock` and `client/src-tauri/Cargo.lock`). Notable ones: libopus
(BSD), OpenH264 (BSD), webrtc-rs (MIT/Apache-2.0), Tauri (MIT/Apache-2.0).

**H.264:** the host encodes video with the graphics card's encoder through
Windows Media Foundation where it can, and otherwise with OpenH264 built from
source. Cisco's patent licence for H.264 covers only Cisco's own OpenH264
binaries, not builds from source. Check whether that matters where you
distribute builds.
