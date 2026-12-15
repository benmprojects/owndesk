# Linux

The Linux app, and a Linux computer as a host.

## Install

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
and those that read the computer's sound and, on Wayland, its screen
(`gstreamer1.0-pulseaudio`, `gstreamer1.0-pipewire`); the AppImage carries
them. The app is built on Ubuntu 22.04 and has been
tried on Ubuntu 26.04.

## Use your PCs and phones from Linux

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

## Control the computer from your other devices (This computer)

1. In the app, open **This computer** and choose **Turn on**.
2. Choose **Show pairing code**, tick what the other device may do, and scan
   the code with OwnDesk on the other device, or open its link there.

What you get, and what it can't do yet:

- **Picture:** the desktop you are signed in to, with the pointer, at up to
  30 frames a second: on X11 every monitor together, on Wayland the monitor
  chosen when the desktop asks. A screen that is not changing sends nothing.
- **Sound:** what this computer plays, when the other device turns Sound on
  (from PulseAudio or PipeWire, which most desktops use).
- **Control:** the mouse, the wheel and the keyboard. Keys are pressed by
  their place on the keyboard, as on a PC; text typed on a phone arrives as
  the characters it is, whatever this computer's keyboard layout.
- **Clipboard and files:** text copied on the other device can be pasted
  here, and files sent here land in Downloads. Nothing comes back the other
  way yet.
- **Allow or Deny:** a device paired without unattended access makes a
  dialog appear here, refused if nobody answers in 30 seconds. **Lock when I
  disconnect** locks this session when the other device leaves.
- **Wayland asks first.** On a Wayland desktop (GNOME, KDE Plasma) OwnDesk
  goes through the desktop's own screen sharing, and the desktop asks: the
  first time a device connects, someone at this computer must choose the
  screen to share and allow remote control. The desktop then remembers, where
  it can, so later connections go straight through; some ask every time. A
  Wayland desktop without that service (xdg-desktop-portal with remote
  desktop) can't be shown: choose an Xorg or X11 session there. See
  [docs/linux-host.md](linux-host.md).
- **While the app is open.** The host runs in the app, as you: it shows what
  you see and nothing else. There is no service, so no lock screen and no
  sign-in screen, and it stops when the app is closed.
- **No single app windows** (the whole desktop only), only one monitor at a
  time on Wayland, and no bar on the screen saying who is connected (a
  Wayland desktop shows its own sharing sign): the **This computer** page's
  log has every sign-in and session.
