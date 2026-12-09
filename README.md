# OwnDesk

Use your own Windows PC's apps from your phone or laptop: one app at a time
in its own window, or the whole desktop. OwnDesk runs on your PC and talks to
your devices directly, over your local network or [Tailscale](https://tailscale.com).
There is no cloud service and no account, and your screens, input and files
never go through anyone else's servers. (The app checks GitHub for its own
updates; you can turn that off.)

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
  typed live from the other device, send it files and text, and hear it. See
  [client/README.md](client/README.md#this-phone-the-phone-as-a-host).

The host runs on Windows 10 (2004 or later) and Windows 11. The app runs on
Windows and Android, and on Android it can be a host as well.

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
- **Passwords:** OwnDesk never stores or replays them. At the lock screen you
  type your own password, live.

See [REMOTE-UNLOCK.md](REMOTE-UNLOCK.md) for how the service reaches the lock
screen.

## Install the host (the PC)

Build it (see below), then in an **administrator** PowerShell in this folder:

```powershell
.\deploy-service.ps1
```

This copies `owndesk.exe` to `C:\Program Files\OwnDesk`, installs the
service, opens the firewall for private and Tailscale networks, and shows a
QR code to pair your first device with unattended access. To update later,
build again and run `.\deploy-service.ps1 -NoPair`; paired devices are kept.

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

## The app (phone and laptop)

The app is in [client/](client/): a Tauri 2 app for Windows (MSI) and Android
(APK). See [client/README.md](client/README.md) to build it. Open it, choose
**Add a PC**, and scan the QR code the PC shows.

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
| `src/session.rs` | One WebRTC session: video, sound, input, data channel |
| `src/capture.rs`, `src/desktop.rs` | Capturing one window (Windows.Graphics.Capture) or the desktop (DXGI) |
| `src/encoder.rs` | H.264 encoding: the graphics card first, then the processor |
| `src/audio.rs` | Sound: WASAPI loopback (whole PC or one app), Opus |
| `src/input.rs`, `src/appwin.rs` | Input, and resizing and fitting windows |
| `src/library.rs` | The Start menu's apps, and starting them |
| `src/transfer.rs`, `src/clipwin.rs` | Clipboard sync and file transfer |
| `src/service.rs`, `src/consent.rs`, `src/indicator.rs`, `src/audit.rs` | The service, the consent prompt, the session bar, the event log |
| `web/index.html` | The viewer page (built into both the host and the app) |
| `client/` | The Windows and Android app (and, in `client/src-tauri/src/phonehost/`, the phone host, which shares `auth.rs`, `store.rs`, `tls.rs` and `audit.rs` with the PC host) |

## Limits

- The host is Windows only.
- Viewers must reach the PC directly: same network, or Tailscale. There is no
  relay server.
- An app window's own title bar is part of the picture, so it shows twice.
- Store (UWP) apps belong to a Windows helper process, so "just this app's
  sound" may not capture them.
- Folders can't be copied yet, only files.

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
