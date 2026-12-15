# Android

The Android app: controlling your PCs from the phone, the phone as a host, and the Company lock.

## Install

Download the `.apk` from
[Releases](https://github.com/benmprojects/owndesk/releases) on the phone and
open it. Android asks you to allow installs from your browser or file app the
first time. The app is not on Google Play.

On Android 17 and later, allow **Nearby devices** when the app asks: Android
blocks connections to devices on your own network without it.

## Use your PC from the phone

Choose **Add a PC** and scan the QR code the PC shows. You get a window
switcher at the top, a dock with touch modes (scroll, trackpad, direct touch),
the keyboard, right-click, sound, clipboard and files, and **Fit to phone**,
which reshapes the PC app to the phone's screen and puts it back afterwards.

## Control the phone from your PC (This phone)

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
  [rendezvous server](away-from-home.md) (**Away
  from home** on the This phone page). In Tailscale on the phone, leave
  **Block incoming connections** off.

## A phone your organisation owns (Company lock)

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

**Android 15 and later block that for an app installed from a downloaded
file** ("restricted setting"), and Samsung's One UI 7 and later has no way to
allow it. OwnDesk's own updates install the way an app store does, so after
OwnDesk has updated itself once the block is gone, however it was first
installed. Until then: install it with adb from a computer
(`adb install -r OwnDesk_<version>.apk`, over USB or Wireless debugging),
which keeps its data, then turn uninstall protection on.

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
[client/README.md](../client/README.md#this-phone-the-phone-as-a-host).
