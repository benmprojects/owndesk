# Changelog

What changed in each release, newest first. Dates are DD/MM/YYYY. Each
release's files are on the [Releases](https://github.com/benmprojects/owndesk/releases)
page; the commit messages have the full detail.

## 0.4.23 (27/12/2026)

- **"Are you sure?" waits for your answer.** In the Windows and Linux app,
  some buttons went ahead without asking: forgetting a PC, removing a device,
  moving files to the PC's Recycle Bin, turning the PC off as a host, getting
  a Tailscale certificate, and setting or removing the company lock. They ask
  first again, and Cancel means nothing happens.
- **The Windows host starts on a freshly installed Windows.** It needed a
  Microsoft component (the Visual C++ runtime) that a new Windows doesn't
  have, and didn't start without it. It is built in now.

## 0.4.22 (26/12/2026)

- **A lost connection comes back by itself.** When the network drops or the
  PC restarts, the viewer keeps trying for 15 minutes and opens the same
  screen or app again, instead of going back to the list after 20 seconds.
  **Try now** and **Stop** are there while it does. A session that someone
  ended, here or at the PC, stays ended, and a PC that asks before letting
  this device in isn't asked until you press **Connect**.
- **Passwords stay out of clipboard syncing.** What a password manager marks
  as private isn't sent when it is copied. From Windows or Linux it goes to
  the PC when you press Ctrl+V in the picture; copied on the PC, it stays
  there unless you choose **Copy it here**. Either way it keeps its mark, and
  on Windows it is taken off the clipboard again after a minute. (Needs this
  version on both; a copy without the mark, as from most password managers'
  browser extensions, can't be told from any other text.)
- **Locked means locked.** The clipboard and files stop as soon as a Windows
  PC is locked. Until now they went on until its sign-in box was showing.

## 0.4.21 (23/12/2026)

- **Access ends when the session does.** Disconnect on the PC's session bar
  now signs the device out as well as ending its sessions, and the clipboard
  and files work only while a session is open. A device without unattended
  access is asked about again if it comes back more than two minutes after its
  last session ended.
- **Taking a permission away works at once.** A device that loses control or
  unattended access while connected is disconnected within a few seconds, and
  connects again with what it has left. Turning off a phone or Linux host
  closes every connection to it.
- **Sign-in is harder to disturb.** Other devices on the network can no longer
  use up the PC's sign-in requests, and a slow sign-in doesn't count towards a
  lockout.
- **Safer updates on Linux.** The download is kept in a folder only you can
  open. On every platform it is checked again just before it is installed.
- **Tailscale is only ever run from Program Files** on a Windows host.

## 0.4.20 (23/12/2026)

- **A phone's Accessibility service can stay on.** Android switches OwnDesk's
  Accessibility service off whenever it stops the app (Samsung's battery care
  does, and some updates), and then nobody could see or touch the phone until
  it was turned on again in Settings. Granted one permission once from a
  computer (`adb shell pm grant io.github.benmprojects.owndesk
  android.permission.WRITE_SECURE_SETTINGS`), OwnDesk turns it back on by
  itself while "This phone" is on: when the app opens, after an update and
  after a restart. The This phone page says which applies.

## 0.4.19 (22/12/2026)

- **Much less battery and data on a phone.** A PC's picture kept streaming
  after you left the OwnDesk app, turned the phone's screen off or minimised
  a window, so the phone went on receiving and decoding video in the
  background for as long as the connection lasted. Now the PC stops
  capturing and sending the picture as soon as the viewer is out of sight,
  and starts again when it's back. A session left out of sight for two
  minutes is closed (unless its sound is on) and opens again by itself when
  you come back. (Needs this version on both the PC and the viewer.)
- **The end of an app-window session is logged**, with the reason, like a
  screen's; before, only its start was.
- **A PC's host updates itself more reliably.** If something (a virus
  scanner, say) held the program for a moment just as the service switched to
  a new version, it gave up until the next update; now it tries again, up to
  five times, 30 seconds apart.
- **Administrator prompts can be answered from an app window.** Windows
  shows its administrator (UAC) prompt on a screen of its own, which an app
  window's picture never showed and its clicks couldn't reach. Now the app
  window you used last switches to that screen while the prompt is up, so
  you can click Yes or type a password, and goes back to the app once the
  prompt has gone (answered from the viewer or at the PC). View-only devices
  aren't switched.

## 0.4.18 (20/12/2026)

- **Fixed: a screen that always streamed black.** On a PC where a monitor
  uses advanced colour (auto colour management, HDR or a 10-bit desktop),
  that screen came through black, whether picked on its own or as part of
  All screens, and stayed black when things moved on it. It now shows
  straight away, still or not.
- **Fixed: the PC's name running under the screen picker.** In a narrow
  viewer window the name now shortens with "…", and the stream figures
  make way first.

## 0.4.17 (17/12/2026)

- **Fixed: a PC that could no longer be reached after privacy mode.** Turning
  privacy mode on could leave the part of the host that runs as the signed-in
  user stuck, with the black cover still on the PC's screens. From then on
  devices could sign in, but screens took most of a minute to open or never
  did, over Tailscale and the rendezvous server alike.
- **A stuck host puts itself right.** The service now checks that this part
  still answers, and replaces it within about a minute if it doesn't.

## 0.4.16 (16/12/2026)

- **Company lock on Windows PCs.** This PC now has the Company lock a phone
  has: IT pairs its own devices, ticks the ones that may always control the PC
  (control and unattended, including at the lock screen), sets an admin PIN
  and locks it. From then on every change to the host — pairing, removing a
  device, permissions, the rendezvous server, turning it off — needs the PIN,
  which opens the settings for 5 minutes. Locked and shut, the page shows only
  the lock, with a ⋮ in the corner for the PIN. The command line follows the
  same lock (`owndesk status` says when it is on).
- **A locked PC holds on to its host for IT.** The OwnDesk service refuses to
  be stopped while locked, Windows restarts it within seconds if it is ended,
  it sets itself back if someone sets it not to start with Windows, and
  uninstalling the app leaves it running. Each such step is written to the
  host's log. Someone who administers the PC can still get past this (for
  example by deleting its files); the log and the PC going offline are what IT
  sees then. The service now also restarts by itself after a crash, locked or
  not.
- **Company lock on Linux computers.** This computer now offers the same lock.
  The Linux host lives in the app, as the person signed in, so while locked
  OwnDesk starts when they sign in (minimised) and closing its window
  minimises it instead of quitting, so the host stays on. If its
  start-at-sign-in entry is removed it is put back within half a minute and
  that is logged. Removing the lock undoes both. Someone at the computer can
  still end OwnDesk; the computer then drops offline for IT.
- **The unlock box explains itself.** The ⋮ menu's explanation line ("Enter the
  admin PIN…") was hidden on a locked phone; it shows now.
- **Linux: device names are shown as they are.** This computer's page changes
  "phone" to "computer" in its own wording, and it also changed people's
  device names ("Helpdesk phone" showed as "Helpdesk computer") and the log.
  Names and the log are now left alone.

## 0.4.15 (15/12/2026)

- **Windows on ARM is now a published, auto-updating build.** ARM64 Windows PCs
  get their own installer (and host and terminal viewer), built and signed
  alongside the x64, Android and Linux files. They now update themselves the
  same way the other platforms do.
- **The phone-host notification is just "OwnDesk" now.** It no longer shows the
  paired-device count when unlocked, matching the company-locked look — only
  the app name. Unlocked, it still carries a Stop button to turn sharing off;
  locked, it does not. (Android requires a notification while the host runs.)

## 0.4.14 (15/12/2026)

- **Company lock, locked: the phone's page is hidden behind the lock.** When
  the phone is company-locked, "This phone" no longer shows all its settings
  greyed out. It shows only the lock card, with a ⋮ menu in the top corner.
  Tapping it asks for the admin PIN; the right PIN opens the settings for five
  minutes, as before, and the whole page comes back.

## 0.4.13 (15/12/2026)

- **A smaller phone-host notification.** It is one short line now, not an
  expanded block; while the phone is company-locked it reads just "OwnDesk",
  with no device count or Stop button. (Android still requires a foreground
  service to show some notification, and where it sits is up to the phone.)

## 0.4.12 (15/12/2026)

- **Company lock: Turn on uninstall protection works.** Android's device
  admin prompt was asked for as a new task, which Android refuses (it closes
  the prompt at once), so the button did nothing. It now opens from
  OwnDesk's own window.
- **Android updates install the way an app store does** (a PackageInstaller
  session that says the update comes from a store), not by opening the
  downloaded file. Android 15 restricts apps installed from a file, device
  admin included; after one update this way OwnDesk is no longer one of them.
  The first such update may ask "Update this app?"; later ones go through
  without asking.
- **Company lock, locked:** a tidier card (the PIN and Unlock on one line,
  Remove below), and the phone's activity log is hidden until the PIN opens
  the settings.

## 0.4.11 (15/12/2026)

- **Terminal viewer (`owndesk-term`)** for Windows and Linux: list, pair and
  connect from a terminal, view only or in control, drawn with Kitty
  graphics, Sixel or half-block characters. It uses the app's saved PCs.
- **A tidier session bar on the PC** (dark, rounded, with a timer) and a
  grouped toolbar in the viewer.
- **Picture quality:** Data saver (15 frames a second, about 1.5 Mbit/s),
  Balanced (as before) or Best (up to 60 frames a second where the PC keeps
  up), remembered for each PC and changed mid-session.
- **Wake-on-LAN:** a PC tells its paired devices how to wake it; **Wake** on
  its card sends the packet, and from away another of your PCs at home passes
  it on.
- **Linux host:** sound (PulseAudio or PipeWire), and Wayland desktops such
  as GNOME and KDE Plasma through the desktop's own screen sharing, allowed
  once at the computer.
- **A trusted certificate for browsers over Tailscale** (`owndesk
  tailscale-cert on`, or This PC in the app). Off by default, because it
  publishes the PC's Tailscale name.
- **Install the browser viewer on a phone or tablet.** The viewer page now
  has a web app manifest and icons, so **Add to Home Screen** (iPhone, iPad)
  or **Install app** (Android Chrome) opens it full screen, like an app.
- **`owndesk status`** prints the service's state, its addresses, paired
  devices, rendezvous server and discovery setting in one go, without
  administrator rights.
- [SKILL.md](https://github.com/benmprojects/owndesk/blob/main/SKILL.md):
  steps an AI assistant can follow to install and check OwnDesk.
- **A new README and documentation** in [docs/](https://github.com/benmprojects/owndesk/tree/main/docs),
  and the Windows host zip's `deploy-service.ps1` now finds `owndesk.exe`
  beside itself.

## 0.4.10 (14/12/2026)

- **Company lock** for phones an organisation owns: chosen devices keep
  unattended control, the phone's app keeps only chosen PCs, the host can't
  be stopped, and every change needs an admin PIN. See
  [Android](https://github.com/benmprojects/owndesk/blob/main/docs/android.md#a-phone-your-organisation-owns-company-lock).

## 0.4.9 (14/12/2026)

- **Linux:** the app for Debian and Ubuntu (`.deb`) and any distribution
  (AppImage), and a Linux computer as a host (X11 desktops).
- Fixed the Android build that 0.4.9's first tag broke.

## 0.4.8 (13/12/2026)

- On a phone, the dock's Keyboard button steps through the phone's keyboard
  and each page of extra keys, instead of the strip always showing.
- The picker lists screens one above the other, so it fits a phone.

## 0.4.7 (13/12/2026)

- Typing from a phone's keyboard goes to the PC letter by letter, and
  corrections and suggestions are followed.
- Extra keys a phone's keyboard lacks: Esc, Tab, Ctrl, Alt, Shift, Win,
  arrows, F1 to F12 and more, with Ctrl/Alt/Shift/Win waiting for the next
  key.

## 0.4.6 (11/12/2026)

- Finding hosts on the local network: a PC or phone whose address changed is
  found again by itself, and **Add a PC** lists the hosts nearby. Pairing
  still needs the code.

## 0.4.5 (11/12/2026)

- **Privacy mode** blanks the PC's screens and ignores its own keyboard and
  mouse while you work.
- **Files on the PC:** browse the PC's drives and folders, send, fetch,
  rename and delete, behind a new Browse files permission that is off by
  default.

## 0.4.4 (11/12/2026)

- Lock on exit can be seen and changed on each saved PC's card.

## 0.4.3 (11/12/2026)

- Phone host: Unlock now opens the PIN entry from an awake lock screen too.

## 0.4.2 (11/12/2026)

- Key combinations the viewing device keeps for itself (Ctrl+Alt+Del,
  Alt+Tab, the Windows key and more), and **Lock the PC when I disconnect**.

## 0.4.1 (10/12/2026)

- Hardening across the host, the apps and the browser viewer: data folder
  ownership, how secrets reach helpers, file names and sizes, the consent
  prompt's back-off, and more.

## 0.4.0 (10/12/2026)

- **This PC:** the Windows installer carries the host, and the app turns it
  on and off, pairs devices and manages them, with administrator approval.

## 0.3.0 to 0.3.2 (10/12/2026)

- **Rendezvous server:** reach a host from another network without
  Tailscale, through a small Cloudflare Worker you deploy to your own
  account. It only passes encrypted data along.
- A paused connection is given 20 seconds before it counts as lost.

## 0.2.0 and 0.2.1 (09/12/2026 to 10/12/2026)

- First release: one app or the whole desktop from a Windows PC to the
  Windows and Android apps or a browser, with per-device keys, QR pairing,
  consent prompts, an audit log, clipboard, files, sound and Link check.
- The Android phone as a host (**This phone**), black-screen mode, and the
  built-in signed updater.
