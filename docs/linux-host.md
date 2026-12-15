# A Linux computer as a host

The Linux app can be controlled from your other devices: open **This
computer** and choose **Turn on**. This page says what that shows and sends,
and what is different on Wayland.

## X11 or Wayland

OwnDesk looks at the session you are signed in to (`XDG_SESSION_TYPE`).

- **X11 (Xorg):** OwnDesk reads the screen and presses keys itself. Every
  monitor is shown together, and nobody at the computer is asked anything
  (apart from the **Allow or Deny** dialog for devices paired without
  unattended access).
- **Wayland (GNOME, KDE Plasma):** a Wayland desktop lets no program read the
  screen or press keys by itself, so OwnDesk uses the desktop's own screen
  sharing service (xdg-desktop-portal, its screen cast and remote desktop
  parts). **The first time a device connects, someone at this computer has to
  answer the desktop's question**: choose the screen to share, and allow
  remote control. On GNOME that is the **Remote Desktop** window: pick the
  screen, switch on **Allow Remote Interaction** (it starts off; without it
  the other device can only watch), leave **Remember This Selection** ticked,
  and choose **Share**. Until then the other device waits, and is told so.
  If nobody answers, or the answer is no, nothing is shown.

  The desktop then gives OwnDesk a token that lets it skip the question next
  time. OwnDesk keeps it in its host folder
  (`~/.local/share/owndesk-client/host/wayland-screen-token.txt`); delete that
  file to be asked again. Whether the desktop gives one depends on the desktop
  and its version: one that does not asks at every connection. While a device
  is connected the desktop shows its own sign that the screen is shared, and
  stopping the share there ends the picture.

  On Wayland one monitor is shown, the one chosen when the desktop asked.

  A Wayland desktop without that service (or without its remote desktop
  part, as on some lighter desktops) can't be shown: OwnDesk says so when
  you turn the host on. Choose an Xorg or X11 session when you sign in there,
  if it offers one.

To use X11 even in a Wayland session (it then sees only X11 programs), start
the app with `OWNDESK_SCREEN=x11`; `OWNDESK_SCREEN=wayland` forces the other
way.

## Sound

When the other device turns **Sound** on, it hears what this computer plays:
whatever goes to the default speakers or headphones, at the desktop's own
volume. It is read from the sound server, PulseAudio or PipeWire (through
PipeWire's PulseAudio service, which desktops that use PipeWire run), and
sent as Opus. This works the same on X11 and Wayland. The `.deb` brings in
the GStreamer plugin it needs (`gstreamer1.0-pulseaudio`); without a sound
server the other device is told the sound could not be sent.

## Copied text on Wayland

Text copied on the other device is offered on X11's clipboard, as before. On
Wayland that reaches Wayland programs where the desktop runs XWayland and
passes its clipboard on (GNOME and KDE both do), and only then. Copying the
other way (from this computer to the device) is not done yet on either.

## What has been tried

- **Sound** (X11 session): a virtual X screen with a PipeWire sound server
  and a test tone, viewed from Chromium on Windows: Opus at 48 kHz stereo,
  50 packets a second, heard (not silent) at the viewer, and stopped when
  Sound was turned off.
- **Wayland on GNOME** (mutter 50 running headless, with the GNOME portal):
  the Remote Desktop window appeared, and once answered the picture, clicks,
  pointer moves, typed text and keys arrived where they should. Later
  connections, after restarting the whole desktop session, went straight
  through without asking. The wheel turns the right way up and down.
- **Not tried:** KDE Plasma, a real (not headless) GNOME session, a screen
  with scaling, more than one monitor, refusing the question, and stopping
  the share from GNOME's own indicator. Copied text on Wayland has not been
  tried.

GNOME misses the first keys sent to a new remote keyboard, so OwnDesk taps
Shift (which types nothing) when a session starts.
