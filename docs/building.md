# Building OwnDesk

Building the host and the apps, and where the code is.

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
| `src/tailcert.rs` | The optional Tailscale certificate for browsers, and renewing it |
| `src/wake.rs`, `src/wol.rs` | Waking a sleeping PC: the adapters a PC reports, sending the packet for a device away from home, and the packet itself (shared with the app) |
| `src/session.rs` | One WebRTC session: video, sound, input, data channel |
| `src/capture.rs`, `src/desktop.rs` | Capturing one window (Windows.Graphics.Capture) or the desktop (DXGI) |
| `src/encoder.rs`, `src/quality.rs` | H.264 encoding: the graphics card first, then the processor; the picture quality settings |
| `src/audio.rs` | Sound: WASAPI loopback (whole PC or one app), Opus |
| `src/input.rs`, `src/appwin.rs` | Input, and resizing and fitting windows |
| `src/library.rs` | The Start menu's apps, and starting them |
| `src/transfer.rs`, `src/clipwin.rs` | Clipboard sync and file transfer |
| `src/service.rs`, `src/consent.rs`, `src/indicator.rs`, `src/audit.rs` | The service, the consent prompt, the session bar, the event log |
| `src/appctl.rs` | Being turned on, managed and kept up to date by the app's This PC page |
| `web/index.html` | The viewer page (built into both the host and the app) |
| `client/src-tauri/src/term/` | The terminal viewer (`owndesk-term`): commands, decoding, drawing, keys |
| `client/src-tauri/src/nativertc.rs` | Linux: the app's own WebRTC peer, for a web view that has none |
| `client/src-tauri/src/phonehost/linuxside.rs` | Linux as a host: the X11 screen, input, clipboard and received files |
| `client/src-tauri/src/phonehost/linuxportal.rs` | Linux as a host on Wayland: the screen and input through the desktop's portal |
| `client/src-tauri/src/phonehost/linuxsound.rs` | Linux as a host: what the computer plays, as Opus |
| `client/` | The Windows, Android and Linux app (and, in `client/src-tauri/src/phonehost/`, the phone host, which a Linux computer uses too, and which shares `auth.rs`, `store.rs`, `tls.rs`, `rendezvous.rs` and `audit.rs` with the PC host) |
| `rendezvous/` | The optional rendezvous server: a Cloudflare Worker you deploy to your own account |

## The app (Windows, Android and Linux)

The app is in [client/](../client/): a Tauri 2 app for Windows (MSI), Android
(APK) and Linux (`.deb`, AppImage). Get it from [Releases](https://github.com/benmprojects/owndesk/releases)
or see [client/README.md](../client/README.md) to build it. Open it, choose
**Add a PC**, and scan the QR code the PC shows (or paste its link).
