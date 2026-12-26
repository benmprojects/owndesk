<div align="center">

<br />

<img src="web/icon-192.png" width="88" height="88" alt="OwnDesk" />

# OwnDesk

**Use your own PC's apps from your phone or laptop, one app in its own window or the whole desktop. Control your Android phone from your PC. Your devices connect to each other directly, with no account and no cloud service in between.**

**[Download](https://github.com/benmprojects/owndesk/releases/latest)** &nbsp;·&nbsp;
**[Docs](docs/)** &nbsp;·&nbsp;
**[Security](docs/security.md)** &nbsp;·&nbsp;
**[Changelog](CHANGELOG.md)** &nbsp;·&nbsp;
**[SKILL.md](SKILL.md)**

[![Latest release](https://img.shields.io/github/v/release/benmprojects/owndesk?label=release&color=1f6fd6)](https://github.com/benmprojects/owndesk/releases/latest)
[![Licence: Apache-2.0](https://img.shields.io/badge/licence-Apache--2.0-1b8a4a)](LICENSE)
![Windows · Android · Linux](https://img.shields.io/badge/runs_on-Windows_·_Android_·_Linux-5a6775)

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/hero-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/hero-light.svg" />
  <img src="docs/assets/hero-light.svg" width="900" alt="A spreadsheet app from a Windows PC shown in its own window on a phone, streamed directly between the two devices: picture and sound go to the phone; touch, keys, clipboard and files go back to the PC, over the same network, Tailscale or your own rendezvous server." />
</picture>

</div>

<br />

> Most remote desktop tools show you the whole screen through someone
> else's servers and expect you to sign up first. OwnDesk opens **just the app you
> need**, in its own window: on a laptop it gets its own taskbar button, and on a
> phone it reshapes to fit the screen. It runs only on **your own devices**: a
> PC, a phone or a Linux computer, connected over your own network, Tailscale,
> or a small relay you deploy to your own free Cloudflare account.

<br />

## Quick start

| Platform | Needs | Download |
| :--- | :--- | :--- |
| **Windows** (app and host) | Windows 10 (2004 or later) or 11, x64 | [`OwnDesk_<version>_x64.msi`](https://github.com/benmprojects/owndesk/releases/latest) |
| **Android** | Android 7+ to control a PC; 11+ to be controlled | [`OwnDesk_<version>.apk`](https://github.com/benmprojects/owndesk/releases/latest) |
| **Linux** | 64-bit Intel or AMD; Debian, Ubuntu or any distribution | [`.deb`](https://github.com/benmprojects/owndesk/releases/latest) or [`.AppImage`](https://github.com/benmprojects/owndesk/releases/latest) |
| **Terminal viewer** | Windows or Linux, any terminal | [`owndesk-term`](docs/terminal.md) |
| **Windows host only** | for a PC that is only controlled | [`OwnDesk-host_<version>_x64.zip`](https://github.com/benmprojects/owndesk/releases/latest) |
| **Any browser** | nothing to install | open the PC's address, for example `https://<pc>:8080/` |

1. **On the PC you want to use:** install the `.msi`, open OwnDesk, choose
   **This PC** and press **Turn on** (Windows asks for administrator approval,
   because the host runs as a service that can reach the lock screen).
2. **Pair your phone or laptop:** in its OwnDesk app choose **Add a PC** and
   scan the QR code the PC shows. Tick what that device may do: view or
   control, clipboard, files, and whether it needs someone at the PC to allow
   it each time.
3. **Connect:** tap the PC, pick an app or a screen. On the same network or
   over [Tailscale](https://tailscale.com) that's all. From anywhere else, set
   up your own [rendezvous server](docs/away-from-home.md) once.

On a phone or tablet without the app (an iPhone or iPad, say), open the PC's
address in the browser and use **Add to Home Screen** to get it full screen,
like an app. With Tailscale, the PC can also get a certificate browsers trust,
so there's no warning to click through ([Tailscale HTTPS](docs/tailscale-https.md)).

<br />

## What you get

- **One app, not the whole screen.** Each app opens in its own window, with
  its own taskbar button on a Windows laptop; resizing the window resizes the
  app on the PC. On a phone, **Fit to phone** reshapes the app to the phone's
  screen and puts it back afterwards.
- **Or the whole desktop:** any monitor or all of them, including the lock
  screen, where you type your own password live.
- **Made for phones:** a window switcher, touch scroll, trackpad or direct
  touch, a keyboard that types as you go, and the keys a phone lacks (Esc,
  Tab, Ctrl, Alt, Win, arrows, F1 to F12).
- **Your Android phone as a host too:** see and control it from your PC,
  unlock it with its PIN typed live, send it files and text, and hear it.
  The [Company lock](docs/android.md#a-phone-your-organisation-owns-company-lock)
  keeps a phone your organisation issues reachable by IT.
- **A Linux computer** can control your PCs and phones, and be controlled,
  with its sound, on X11 or Wayland ([Linux](docs/linux.md)).
- **Clipboard and files** both ways (passwords marked private by a password
  manager are held back until you paste them), a **file manager** for the PC's drives
  (behind its own permission), and **sound** from the whole PC or one app.
- **Comes back by itself** when the network drops or the PC restarts.
- **Privacy mode** blanks the PC's screens while you work, and **Lock when I
  disconnect** locks it as you leave.
- **Picture quality:** Data saver for mobile data, Balanced, or Best (up to
  60 frames a second), remembered for each PC and changed without
  reconnecting ([more](docs/quality.md)).
- **Wake a sleeping PC:** **Wake** on its card sends a Wake-on-LAN packet,
  and when you're away another of your PCs at home passes it on
  ([more](docs/wake-on-lan.md)).
- **Link check** explains the connection in plain words: the network, delay,
  lost packets, frame rate and picture quality.
- **A terminal viewer** too: see and control a PC from a terminal (Kitty
  graphics, Sixel, or coloured characters in any terminal), even over SSH
  ([more](docs/terminal.md)).
- **Updates itself** from signed releases.

<br />

## How it compares

| | **OwnDesk** | TeamViewer / AnyDesk | RustDesk | Chrome Remote Desktop | Windows Remote Desktop |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **One app in its own window** | **Yes** | No | No | No | RemoteApp, on Windows Server |
| **Account needed** | **No** | TeamViewer: for unattended access | No | Google account | No |
| **Whose servers connect you** | **None**, or your own relay on Cloudflare | The vendor's | Theirs, or your own | Google's | None (your network or VPN) |
| **Control an Android phone from a PC** | **Yes** | Yes (AnyDesk: a plug-in per phone maker) | Yes | No | No |
| **View from a browser, nothing installed** | **Yes** | Web client, signed in | Web client (preview) | Yes | Only with Windows Server's web access |
| **Linux computer as a host** | X11, or Wayland (allowed once at the computer) | Yes | Yes | Yes | No |
| **macOS or iOS as a host** | No | Yes (macOS) | Yes (macOS) | Yes (macOS) | No |
| **Help a stranger at short notice** | No: devices are paired first | **Yes** | **Yes** | **Yes** | No |
| **Open source** | **Apache-2.0** | No | AGPL-3.0 | No | No |
| **Cost** | **Free** | Free for personal use, paid for work | Free; paid server edition | Free | With Windows Pro |

<sub>Checked in December 2026 against each product's own pages and documentation. Features and terms change: if something here is out of date, please [open an issue](https://github.com/benmprojects/owndesk/issues).</sub>

OwnDesk is for **your own devices** (or your organisation's), set up once and
paired. For one-off support calls to people you've never paired with, the
tools on the right are the better fit.

<br />

## Under the hood

<div align="center">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/arch-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/arch-light.svg" />
  <img src="docs/assets/arch-light.svg" width="900" alt="Your devices (the OwnDesk app on Windows, Android or Linux, or a browser) connect to your hosts (a Windows PC, an Android phone or a Linux computer) over the same network or Tailscale, or through an optional rendezvous server on your own Cloudflare account that sees only encrypted data. No OwnDesk account or cloud." />
</picture>
<br /><br />
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/stack-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/stack-light.svg" />
  <img src="docs/assets/stack-light.svg" width="900" alt="What OwnDesk is built with: the Windows host in Rust with Windows.Graphics.Capture, DXGI, H.264 on the graphics card or OpenH264, and WASAPI to Opus; the Android host with MediaProjection, Accessibility and MediaCodec; the Linux host with X11 or Wayland (portal and PipeWire), OpenH264, XTEST or the portal, and PulseAudio or PipeWire sound; and the app in Tauri 2 on WebView2, Android WebView and WebKitGTK, sharing one viewer page, WebRTC and pinned HTTPS." />
</picture>
</div>

<br />

- **Direct, encrypted connections.** Video and sound are WebRTC (DTLS-SRTP)
  between the two devices; everything else is HTTPS pinned to the host's own
  certificate.
- **A key pair on every device** (Ed25519), sealed by the platform where it
  can be (DPAPI on Windows, the Keystore on Android). Pairing is a QR code with
  a one-time code that expires in 5 minutes; there are no shared passwords.
- **Permissions per device:** view or control, clipboard, files, browse the
  PC's files, and unattended access. Without unattended access, the person at
  the PC is asked every time.
- **Everything is logged** (the Windows event log, or the phone's own log):
  pairing, sign-ins, sessions, permission changes and every file.
- **The rendezvous server is trusted with nothing.** It joins two devices and
  passes along the same pinned, encrypted connection; it can't read, change or
  pretend to be either end.

The details, including what OwnDesk *can't* protect against, are in
[docs/security.md](docs/security.md).

<br />

## Command line

The Windows host has a plain-text command line, for people and for scripts or
AI assistants (see [SKILL.md](SKILL.md)):

```powershell
owndesk status                       # the service, its addresses, paired devices and settings
owndesk pair --unattended            # QR code for one of your own devices
owndesk devices                      # paired devices and what each may do
owndesk set <device> files=off       # change what a device may do
owndesk revoke <device>              # remove a device; its session ends at once
owndesk rendezvous set <url> <key>   # reach this PC from other networks
owndesk tailscale-cert on            # a certificate browsers trust, from Tailscale
```

Run them in an administrator terminal to manage the service. More in
[docs/windows-host.md](docs/windows-host.md).

<br />

## Documentation

| | |
| :--- | :--- |
| [Windows host](docs/windows-host.md) | Installing the service by hand, pairing and managing devices |
| [Android](docs/android.md) | The app, the phone as a host, and the Company lock |
| [Linux](docs/linux.md) | The Linux app, and a Linux computer as a host |
| [Away from home](docs/away-from-home.md) | Your own rendezvous server on Cloudflare |
| [Picture quality](docs/quality.md) | Data saver, Balanced and Best |
| [Wake-on-LAN](docs/wake-on-lan.md) | Waking a sleeping PC, and the settings it needs |
| [Tailscale HTTPS](docs/tailscale-https.md) | A trusted certificate for the browser viewer |
| [Terminal viewer](docs/terminal.md) | `owndesk-term`: a PC in your terminal |
| [Security](docs/security.md) | How it protects you, and its limits |
| [Remote unlock](REMOTE-UNLOCK.md) | How the service reaches the lock screen |
| [Building](docs/building.md) | Building it yourself, and where the code is |
| [The apps in depth](client/README.md) | Everything about the Windows, Android and Linux app |

<br />

## Limits

OwnDesk is young software, used so far on a small number of PCs and phones.
Read [docs/security.md](docs/security.md) before installing it on PCs other
people use.

- Hosts are Windows PCs, Android phones and Linux computers (X11, or
  Wayland where the desktop has screen sharing). There is no host or app for
  macOS or iOS (a browser can view from them).
- A Linux host shows the whole desktop only (on Wayland one monitor, once
  someone at the computer allows it), while the app is open; see
  [Linux](docs/linux.md).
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

<br />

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

---

<div align="center">
<sub>
<a href="LICENSE">Apache-2.0</a> · <a href="SECURITY.md">Report a security problem</a> · <a href="CHANGELOG.md">Changelog</a> · <a href="https://github.com/benmprojects/owndesk/issues">Issues</a>
</sub>
</div>
