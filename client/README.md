# The OwnDesk app

A desktop app for connecting to paired OwnDesk hosts. It is built with Tauri 2:
a Rust core plus the system's web view (WebView2 on Windows, WebKitGTK on
Linux, Android's WebView on a phone).

## What it does

- **Machine list.** Shows every paired PC with its online or offline status
  (checked every 20 s, trying all its addresses at once), its permissions and
  when you last connected. From each card you can connect, rename or forget it,
  and wake a PC that is asleep (see [Waking a PC](#waking-a-pc)).
- **Pairing.** On the PC, run `owndesk pair` (in an administrator terminal
  for the service). Then choose **Add a PC** in the app and either:
  - scan the QR code with a webcam,
  - open a picture or screenshot of the QR code, or
  - paste the pairing link (pasting it anywhere on the page also works).
- **Viewer.** The same page as the browser viewer (`../web/index.html`, copied
  into `ui/` at build time), running in "app mode". It supports zoom,
  trackpad, keyboard and switching screens. Full screen makes the whole window
  full screen.

## App windows

On Windows, picking an app (not a screen) opens it in a window of its own:

- sized to the app's real size (shrunk to fit the screen if needed), and
  cascaded from the centre of the screen;
- with the app's icon and title ("app — PC", kept up to date), and its own
  taskbar button (its own AppUserModelID; pinning is turned off);
- resizing the window resizes the app on the PC, and the window follows if
  the app is resized there.

Up to six apps from one PC can be open at once. Closing a window ends that
app's session. If the session ends (for example, the person at the PC clicks
Disconnect), the window says why and offers Reconnect. Screens still stream
in the main window.

## When the connection is lost

If the network drops or the PC restarts, the viewer tries again by itself for
15 minutes and opens the same screen or app, on whatever address the PC
answers now (its rendezvous server included). It waits while the viewer is out
of sight. **Try now** doesn't wait for the next attempt; **Stop** gives up. If
the PC would have to ask someone there first, the viewer says so and waits for
you to press **Connect**. A window that was closed meanwhile can't be opened
again, and the viewer says that too.

## On a phone

The viewer uses a phone layout on touch screens:

- **Top capsule:** the current window. Tap it to switch windows or open the
  app library; swipe it left or right for the next or previous window.
- **Dock:** touch mode (Touch scroll, Trackpad, Direct touch), layout (Fit to
  phone or Original), keyboard, right-click (the next tap right-clicks) and
  More (view density, zoom to fit, full screen, disconnect).
- **Keyboard:** the phone's own keyboard types on the PC letter by letter,
  including while it is still building a word, and a word it corrects or
  swaps for a suggestion is corrected on the PC too (Backspaces, then the new
  text). Tapping the picture starts a new run, so the keyboard never goes
  back over text the caret has moved away from.
- **Extra keys:** each press of the dock's Keyboard button moves on one step:
  the phone's own keyboard, then that keyboard with a page of the keys it
  lacks, one page a press, then everything put away. The pages are **Keys**
  (Esc, Tab, Ctrl, Alt, Shift, Win, Start, Menu, Ins, Del), **Arrows** (with
  Home, End, PgUp, PgDn), **F1-F12** and **123** (digits and sums), and the
  button shows the name of the page that is up. Ctrl, Alt, Shift and Win wait
  for the next key, from the page or from the phone's keyboard, so Ctrl then
  C is Ctrl+C; tap one again to call it off. Arrows, Backspace and Del repeat
  while held. Beside the keys, one button shows or hides the phone's own
  keyboard (the page of keys stays, with more of the picture in view) and
  another puts everything away at once. Win and Start are only there for a
  whole PC screen.
- **Fit to phone** resizes the app on the PC to the phone's shape and puts it
  back afterwards, even after a crash. It leaves a window alone once someone
  at the PC moves it.

## App library

"All apps" lists everything in the PC's Start menu, Store apps included, with
search. Choosing one starts it on the PC (control permission needed) and opens
its window when it appears.

## Clipboard and files

Needs the PC to allow this device the clipboard or files permission
(`owndesk set <device> clipboard=on files=on`), and a connection open.

- **Clipboard:** on Windows, copy on either side and paste on the other (text
  and pictures). On a phone, text copied on the PC lands on the phone by
  itself; **More → Paste to PC** sends the phone's copied text and pastes it.
- **Passwords:** what a password manager marks as private isn't synced. Press
  Ctrl+V in the picture to send and paste it; one copied on the PC is only
  mentioned, with **Copy it here**. See [security](../docs/security.md).
- **Files to the PC:** drop files on the window (Windows), **Send files** on
  the toolbar, or **More → Send files to PC** on a phone. They land in the
  PC's Downloads folder and on its clipboard, ready to paste into a folder.
- **Files from the PC:** copy them in Explorer on the PC, then choose **Get**
  in the viewer. Windows saves them in Downloads; a phone asks where.
- Nothing moves while the PC is locked or at the sign-in screen.

## Files on the PC (the file manager)

**Files** on the streaming toolbar (**More → Files on the PC** on a phone)
opens the PC's folders: its drives, and the signed-in person's Desktop,
Documents and Downloads. From there you can send files and folders into the
folder you are looking at, fetch what you tick, and make, rename and delete
folders and files.

- **It needs its own permission.** *Browse files* is off for every device
  until you turn it on for that device on the PC (**This PC**, in the list of
  paired devices, or `owndesk set <device> browse=on`). A device with it can
  read and change anything the signed-in person can, so give it to your own
  devices only. Sending, making, renaming and deleting also need Control. It
  only works while the device has a session open, and not while the PC is at
  its lock or sign-in screen.
- **This device's own files stay with the system's dialogs.** What you send
  is picked in the system's file or folder dialog, or dropped on the window;
  what you fetch goes into a folder you choose there. The page itself can't
  look through this device's files.
- **An interrupted copy carries on.** While it arrives, a file sits beside
  where it is going as `.name.tag.owndesk-part`, and takes its real name only
  when it is whole. Copy the same file to the same place again and it starts
  from where it stopped. A file already there is never written over: the new
  one gets a name of its own, like `report (2).pdf`.
- **Delete goes to the PC's Recycle Bin**, so it can be undone there. On a
  drive with no Recycle Bin (a network or USB drive) it is refused.
- Paths are on lettered drives only: a network share is reached through its
  drive letter. On a phone, files can be sent and fetched but not folders.
- What is sent, fetched, made, renamed and deleted is written to the PC's
  audit log.

## Sound and screens

- **Sound** is off until you turn it on: **Sound off/on** on the main window's
  toolbar or the streaming toolbar, or **More → Sound** on a phone. It holds for
  every OwnDesk window on this device. A screen plays everything the PC
  plays; an app window plays only that app. The PC's own speakers keep playing.
- **Screens:** on a full-desktop PC, **Next screen** (or Ctrl+Alt+Right and
  Ctrl+Alt+Left) cycles through All screens and each monitor. On a phone,
  swipe the top bar.

## Keys and locking

- **Keys** on the streaming toolbar (**More → Keys** on a phone) sends the
  combinations your own device keeps for itself or can't send at all:
  Ctrl+Alt+Del, Alt+Tab, Alt+F4, the Windows key, Win+D, Ctrl+Shift+Esc,
  Esc and Print Screen, and **Lock the PC now**. With a single app open
  instead of a whole screen, only Alt+F4, Esc and the lock are offered: the
  Windows keys would let you leave the app you were given, and the PC
  refuses them there.
- **Ctrl+Alt+Del** needs the PC's OwnDesk installed as a service. Windows
  has a policy for it, "Disable or enable software Secure Attention
  Sequence", which by default leaves services out. If nobody has set that
  policy on the PC, OwnDesk sets it to "Services" for the moment of the key
  and takes it away again two seconds later. If somebody has set it and it
  leaves services out, OwnDesk leaves it alone and tells you.
- **Lock the PC when I disconnect** (in the same menu; **More → When I
  disconnect** on a phone) is remembered for each PC on this device. The PC
  does the locking when your session ends, however it ends, so a connection
  that is lost locks it too. Switching to another screen of the same PC is
  not a disconnect. It applies to whole-screen sessions, and needs the
  Control permission. The same setting is on each PC's and phone's card on
  the main window (the lock button, and a **Locks on exit** label when it is
  on), so it can be seen and set before connecting.

## Privacy mode

**Privacy mode** (in the Keys menu; **More → Privacy mode** on a phone)
covers the PC's own screens in black and blocks its own keyboard and mouse
while you control a whole screen, so nobody nearby sees or disturbs what you
are doing. You still get the real picture: the cover is a window Windows
leaves out of screen capture. It is remembered for each PC on this device,
needs the Control permission, and ends with the session.

- **Anyone at the PC can end it.** Ctrl+Alt+Del always gets through a
  blocked keyboard, and it turns privacy mode off: the screens come back,
  the keyboard and mouse work again, and you are told. The cover says so,
  and the session bar stays visible above it. The PC locking by itself ends
  it too. Your own Ctrl+Alt+Del and lock from the Keys menu don't, and nor
  does an administrator prompt.
- **What it doesn't hide:** the mouse pointer, and what Windows draws above
  every ordinary window (the Start menu, notifications, the Alt+Tab
  switcher). A menu or tooltip can show for a moment before the cover is
  back over it. The sign-in, Ctrl+Alt+Del and administrator-prompt screens
  are not covered.
- **Switching screens** ends one session and starts another, so the PC's
  screens show for a moment in between.
- The PC's own keyboard and mouse are stopped by a filter that lets through
  only input sent by software, which is what a viewer's input is. Another
  remote-control program running on the PC can therefore still type.

## Link check

**Link** on the toolbar (or **Link check** on the main window, Ctrl+Alt+L, or
**More → Check the link** on a phone) measures the connection for 5 seconds
and explains it in plain words: which network, delay, steadiness, lost
packets, frame rate and picture quality, with an overall verdict. The last 20
checks for each PC are kept on this device under **Earlier checks**.

**Picture quality** (in the Link check window, or **More → Picture quality**
on a phone) picks **Data saver** (15 frames a second, about 1.5 Mbit/s, for
mobile data), **Balanced** (30 and about 6 Mbit/s, the usual) or **Best** (up
to 60 and about 15 Mbit/s). It is remembered for each PC on this device and
changes straight away, without reconnecting. See
[docs/quality.md](../docs/quality.md).

## Finding PCs on this network

The app searches the network it is on for OwnDesk hosts: PCs with the host
turned on, and phones that can be controlled.

- **Saved PCs are found again by themselves.** When a PC's address changes
  (the router hands it a new one), the app looks for it on the local network,
  checks it is the same PC (its certificate, over the pinned HTTPS
  connection) and keeps the new address. There is nothing to do.
- **Add a PC lists what is there.** Open **Add a PC** and the PCs and phones
  that answered are shown, with the ones already added marked. Picking one
  says where on it to get the pairing code. Pairing still needs that code:
  being found gives no access.
- **How it works.** The app sends a small broadcast question on UDP port
  28080, a few times over about two seconds. Each host answers the asker with its name, its certificate
  fingerprint, its port and whether it is a PC or a phone, which is what it
  already tells anything on the network that connects to it. An answer is
  only a hint: no address is used before the certificate check. Hosts answer
  private (LAN) and Tailscale addresses only, a few times a second at most.
  A search reaches the same network only, not across routers, past a guest
  Wi-Fi's isolation, or over Tailscale.
- **Hiding a host.** A host answers unless it is told not to: **This PC → On
  this network → Hide this PC** (or `owndesk discovery off`), and the same on
  **This phone**. A hidden host is still reached at the addresses devices
  know for it, but it is not found again if its address changes.
- A phone holds a Wi-Fi multicast lock while it can be controlled, so that
  Android lets the question through. A phone asleep on Wi-Fi still misses
  some broadcasts, which is why the question is repeated; if a search misses
  it, the next one (the main window looks every 20 seconds) usually finds it.

Code: `src/discovery.rs` at the top of the repository (the question, the
answer and the host's side, shared with the phone host) and `src/finder.rs`
here (searching, and keeping a found address).

## Waking a PC

A PC that doesn't answer shows **Wake** on its card. The app sends the
standard Wake-on-LAN packet (UDP broadcast to port 9) on every network this
device is on, says "Waking … this can take a minute." and checks for the PC
every few seconds for about two and a half minutes.

- The PC tells a device how to wake it (each network card's MAC address and
  network) when the device signs in, and the app keeps that with the PC. A PC
  paired before this needs one connection while it is on.
- From another network, the app also asks one of your other PCs on the
  sleeping PC's network to send the packet (`POST /api/wake`). It picks PCs
  that told it about a card on the same network, that this device may
  control unattended, most recently used first, and reaches them the usual
  way, rendezvous server included. The PC that sends it writes it to its
  audit log.
- On Android this is a plain UDP broadcast from the Rust core: it needs no
  permission beyond those the app already has.
- The PC's BIOS and network card must be set up for it: see
  [../docs/wake-on-lan.md](../docs/wake-on-lan.md).

Code: `src/wake.rs` here, and `src/wol.rs` at the top of the repository
(the packet, shared with the PC host).

## This phone (the phone as a host)

On Android, **This phone** (on the machine list) lets your other devices see
and control the phone. They pair with it the way they pair with a PC: the
phone shows a QR code and a link, with the same per-device permissions
(control, unattended, clipboard, files). The phone host is the PC host's own
pairing, sign-in, certificate and audit code (`src/auth.rs`, `store.rs`,
`tls.rs`, `audit.rs`, shared by path in `src-tauri/src/phonehost/`), so every
app and the browser viewer connect to it unchanged.

Android sets the limits:

- **The picture.** OwnDesk's Accessibility service takes a screenshot about
  once a second, with no prompt; that is the always-available view. For
  smooth video, choose **Smooth** on the viewer: the phone shows Android's
  screen-sharing prompt, which you can tap on the picture from the other
  device. Android ends screen sharing each time the phone locks (Android 15
  QPR1 and later), so after a lock it's back to snapshots until you choose
  Smooth again.
- **The lock screen** is hidden from screenshots and screen sharing. **Unlock**
  opens a PIN pad on the viewer; each key is pressed on the phone's own PIN
  entry as you press it, and OwnDesk never keeps the PIN.
- **Touch.** Clicks and drags become taps, long presses and swipes; the wheel
  scrolls; right-click is Back. The bar over the picture has Back, Home,
  Recents and Notifications. Typing goes into the focused text field
  (Ctrl+C, Ctrl+X, Ctrl+V and Ctrl+A work too). In a password field Android
  only lets a service set the whole text, so what you have typed into that
  one field is held in the phone's memory while you type in it; it is wiped
  when you move to another field, when the session ends, and after a minute
  without a key, and is never stored or sent back. The lock screen's PIN is
  different: each key is pressed as you press it and nothing is held.
- **Black screen.** The viewer's **Black screen** button covers the phone's own
  screen in black at its lowest brightness while you control it, and is
  remembered per viewing device. The picture then comes from screenshots of
  the windows underneath (Android 14 and later), about one a second, so
  smooth video is off while it is on. The panel is still powered, and the
  status bar is not shown. Anyone holding the phone can end it by pressing
  the power button twice; the black screen says so.
- **Lock on exit.** The viewer's **Lock on exit** button has the phone lock
  itself when your session ends, a lost connection included. It is
  remembered for each phone on the viewing device.
- **Clipboard and files go one way, to the phone.** Android doesn't let a
  background app read the clipboard. Files arrive in the phone's Downloads.
- **Sound** comes with smooth video only (Android shares sound only with the
  screen), and only what apps play: apps can opt out, and calls never
  included. Allow it once under **This phone > Phone sound**.
- **Staying on.** While the host is on, a notification says so, with a Stop
  button. It is the quietest Android allows for a foreground service: lowest
  importance, no status-bar icon, and not on the lock screen; it sits at the
  bottom of the shade. Android requires some notification, and it is also the
  one visible sign to whoever holds the phone that it can be controlled. Allow OwnDesk to run unrestricted in the background (This phone >
  Run in the background). After the phone restarts, Android starts the
  Accessibility service again and it brings the host back.

To turn on the Accessibility service on a sideloaded app, Android 13 and later
first need **App info > ⋮ > Allow restricted settings** for OwnDesk.

The Android side is in `android/`: `HostService.kt` (the foreground service
and notification), `OwnDeskAccessibility.kt` (screenshots, gestures, typing,
the PIN pad), `Streamer.kt` (the hardware H.264 encoder fed by screenshots or
screen sharing), `Projection.kt` (the screen-sharing prompt and the wake and
unlock screen), `AudioCapture.kt` (Opus), `Files.kt` and `Bridge.kt`, a
token-protected local connection to the Rust side for video, sound and input.

### Company lock

`src-tauri/src/phonehost/lock.rs`. Locking keeps the chosen paired devices
(given control and unattended access) and saved PCs, removes the rest and any
pending pairing code, and writes `host/lock.json` (the PIN as PBKDF2-SHA256,
210,000 rounds, with its own salt) and an empty `host/locked` marker the
Android side reads. While locked, every command that changes the host or the
saved PCs (`phone_host_stop`, `_pair`, `_revoke`, `_set`, `_rename`,
`_visible`, the rendezvous commands, `pair`, `rename_host`, `forget_host`)
is refused unless the PIN opened the settings in the last 5 minutes
(`phone_lock_open`). Five wrong PINs, then a wait that doubles each time
from a minute. `phone_lock_remove` takes the PIN too.

On Android: `OwnDeskAdmin.kt` is a device admin with no policies (an active
admin can't be uninstalled until switched off), and leaves `host/admin-off`
if it is switched off, which goes into the log at the next start. The
notification has no Stop button while `host/locked` exists, and the
Accessibility service brings the app back after a restart as it does for a
host that was on.

## Security

- **Device key.** On first run this device makes an Ed25519 key pair. The
  private key is stored in `%APPDATA%\owndesk-client\identity.bin`,
  encrypted with DPAPI for the signed-in Windows user, and never leaves the
  PC. Every host knows this device by the same id (first 8 bytes of
  SHA-256 of the public key).
- **Pinned HTTPS.** All traffic to a host goes through the Rust core, over
  HTTPS pinned to the certificate fingerprint from the QR code. A PC
  presenting any other certificate fails the handshake with "this is not the
  PC you paired with". The handshake signatures are still checked, so an
  impostor cannot reuse the real certificate without its private key.
- **No direct host access from the page.** The page cannot reach a host
  itself (its content security policy allows only the app's own files and
  IPC). It asks the core through `host_request`, which only allows
  `/api/...` paths. Video and input travel directly over WebRTC (DTLS-SRTP),
  set up over the pinned connection.
- **Session tokens** stay in memory only. The app signs in again when one lapses.

## This PC (the Windows host, from the app)

The installer puts the host program beside the app as `owndesk-host.exe`
(`tauri.windows.conf.json` bundles `target/release/owndesk.exe`, so build the
host before the app). The **This PC** page (`ui/pc.html`, `src/thispc.rs`)
turns it on and manages it.

- **What the page shows** needs no approval: whether the service is running
  (asked of the service manager) and the status the running host publishes in
  `%ProgramData%\owndesk-public\status.json`: version, addresses, paired
  devices' names and permissions, the rendezvous server's address and state,
  whether it answers searches of the network, and whether browsers get a
  Tailscale certificate ([docs/tailscale-https.md](../docs/tailscale-https.md)).
  Ordinary users can read that file but not change it. It holds no keys.
- **What the page changes** needs administrator approval each time. The app
  starts `owndesk-host.exe app-do <port>` elevated (Windows shows its
  prompt). The host program connects back to a localhost port the app opened,
  takes one request and answers it. The app answers only the connection that
  Windows says belongs to the program it just started, and ignores any other.
  A pairing link or a server key travels over that connection only: not on a
  command line, not in a file.
- **Turning on** copies the host to `owndesk.exe` in the same folder and
  installs the service from that copy, so the installer never has to replace
  a running program. The service then follows the app's copy: after an app
  update it swaps itself for the new version and restarts (`src/appctl.rs`
  in the host). If the app is uninstalled, the service removes itself.
- **A host installed by hand** (`deploy-service.ps1`) is shown as "installed
  separately" and left alone until you press **Let the app keep it up to
  date**.

## Away from home (rendezvous server)

A host can be given a rendezvous server (see
[../rendezvous/README.md](../rendezvous/README.md)); the app needs no
setting of its own. The host tells each paired device about its server at
sign-in, and pairing links carry it (`&rv=…&rk=…`), so a device can even be
paired from another network.

- **When it is used.** The app tries the host's addresses first (local
  network, Tailscale). If none answers, it asks the server for the host. A
  direct address always wins when both work, so being at home never goes the
  long way round. The machine list then says "Online · away from its
  network", and the picker shows an "Away from its network" chip.
- **What travels where.** The same pinned HTTPS connection runs through the
  server as a tunnel (`net.rs`: the address `rendezvous`), so the server
  carries ciphertext only, and a host that is not the one you paired with
  still fails the handshake. Sign-in, the window list, clipboard and files
  all go that way. Video is WebRTC as always; for these sessions the page
  gets STUN and, if the server has a TURN key, relay addresses (the
  `ice_servers` command), and the host does the same. **Link check** says
  whether a session ended up direct or relayed.
- **The server key** is stored with the host's entry in `hosts.json`, sealed
  like the device key. It is never shown in the app.
- **A host the app has not been told about.** A host tells a device its
  server only during a direct connection. If a host turned its server on
  while the device was away, the app asks the servers it knows from its
  *other* hosts whether that host is connected there (your own devices
  usually share one server) and uses the one that says yes. Nothing is
  trusted because of that answer: the connection is still pinned to the
  certificate the device paired with. Those servers do learn that this
  device asked about that host.
- **A phone as a host** is set up on the This phone page, under **Away from
  home**: one tap to use the same server as a PC it is paired with, or the
  address and key typed in.

### Testing the rendezvous route

Everything up to the video can be tested on one PC, with no Cloudflare
account:

```powershell
# 1. A local server (terminal 1)
cd rendezvous; npm install
"OWNDESK_KEY=dev-key-0123456789abcdef" | Set-Content .dev.vars -NoNewline
npx wrangler dev --port 18787

# 2. A host with its own data folder, pointed at it (terminal 2)
$env:OWNDESK_DATA = "$env:TEMP\owndesk-rv-host"
cargo run -- rendezvous set http://127.0.0.1:18787 dev-key-0123456789abcdef
cargo run -- 8095

# 3. An unattended pairing link, then the test (terminal 3)
$env:OWNDESK_DATA = "$env:TEMP\owndesk-rv-host"
cargo run -- pair --unattended --port 8095      # copy the "Link:" line
Remove-Item Env:OWNDESK_DATA
$env:OWNDESK_TEST_LINK = '<the link>'
$env:OWNDESK_CLIENT_DATA = "$env:TEMP\owndesk-rv-client"
cargo test --manifest-path client/src-tauri/Cargo.toml -- --ignored through_a_rendezvous_server
```

The test pairs, signs in and makes signed-in calls using only the tunnel,
and checks that a wrong server key and a wrong host certificate are both
refused. Whether video gets through real networks (and the relay) can only
be seen with a deployed server and two devices on different networks.

## Build

```powershell
cd client
npm install          # once: the Tauri CLI
npx tauri build      # MSI in src-tauri\target\release\bundle\msi
```

The first `tauri build` downloads the WiX toolset to make the MSI. For
development, `cargo build` in `src-tauri` and run
`src-tauri\target\debug\owndesk-client.exe`. Two environment variables help
with testing:

- `OWNDESK_CLIENT_DATA=<folder>` keeps the test data apart.
- `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9333` lets a
  DevTools script drive the page.

## Android

The same code builds an Android app:

- **Device key.** It is sealed with an AES-256-GCM key held in the Android
  Keystore, via the small Kotlin plugin `android/KeystorePlugin.kt` (copied
  into the generated project by the build script). The sealed file lives in
  the app's private folder.
- **Scanning.** "Scan with camera" opens the native scanner
  (`tauri-plugin-barcode-scanner`, ML Kit), not a WebView camera feed.
  Opening a picture of the QR code and pasting the link also work.
- **Layout.** The machine list has a phone layout. The viewer defaults to
  trackpad mode, with pinch-zoom (built in v1).

```powershell
& client\build-android.ps1             # optimised arm64 APK for phones
& client\build-android.ps1 -Emulator   # debug x86_64 APK for the emulator
& client\build-android.ps1 -Debug      # debug arm64 APK (its WebView can be inspected)
```

Prerequisites: Android Studio (for its Java), the SDK, NDK 30 under
`%LOCALAPPDATA%\Android\Sdk`, and
`rustup target add aarch64-linux-android x86_64-linux-android`.

- **Signing.** Release builds are currently signed with this PC's Android
  debug key (see `gen/android/app/build.gradle.kts`). They are for testing
  and sideloading only. For a release, create your own key and set it in
  `build.gradle.kts`.
- **Optimiser rules.** `gen/android/app/owndesk.pro` keeps the Keystore
  plugin and the ML Kit parts that are loaded by reflection.
- **Testing on the emulator.** Use the `-Emulator` build. The arm64 build
  crashes on an x86 emulator as soon as it uses TLS, because the
  emulator's ARM translation has no AES instructions. That is an emulator
  limit, not a bug in the app.

## Linux

The same code builds a Linux app (`.deb` and AppImage, for x86-64), which is
both the app and, on the **This computer** page, a host.

- **Video without WebRTC in the web view.** WebKitGTK is built without
  WebRTC on Debian and Ubuntu, though it decodes H.264 and Opus when handed
  them (WebCodecs). So the app makes the connection itself
  (`src-tauri/src/nativertc.rs`, the same `webrtc` crate as the hosts): it
  offers to receive video and sound, puts the RTP back into whole pictures,
  asks for a key picture after a loss, and passes pictures and sound to the
  page over a Tauri channel. In the page, `AppPeer` (in `web/index.html`)
  stands in for `RTCPeerConnection` with just what the viewer uses: it
  decodes with `VideoDecoder`, draws on a canvas and plays the canvas in the
  `<video>` element, and plays sound through Web Audio. `getStats()` gives
  the figures Link check reads, in a browser's shape. Where the web view does
  have WebRTC (Windows, Android, a browser) nothing changes.
- **Decoding on the processor.** GStreamer picks a graphics-card H.264
  decoder whenever one is registered, and one that is present but does not
  work (NVIDIA's under WSL, VA-API with no driver) decodes nothing. So the app
  takes those out of the running at start (`GST_PLUGIN_FEATURE_RANK`, see
  `lib.rs`) unless `OWNDESK_HARDWARE_DECODE=1` or that variable is already set.
- **The device key** is kept as SSH keeps its keys: a file only this user can
  read (mode 600) in a folder only this user can open (700), under
  `$XDG_DATA_HOME/owndesk-client` (`~/.local/share/owndesk-client`). There is
  no keyring every Linux desktop has.
- **This computer (the host).** The phone host (`src-tauri/src/phonehost/`)
  runs here too, with `phonehost/linuxside.rs` in place of the Android side:
  the X11 root window read about 30 times a second with the pointer drawn in
  (XFixes), OpenH264 on the processor, input through XTEST (keys by their
  place, typed text by its characters, lending a spare key code for one the
  keyboard lacks), text from a viewer offered as the CLIPBOARD selection,
  received files moved into Downloads, and an Allow / Deny dialog for devices
  without unattended access. Sound (`phonehost/linuxsound.rs`): the sound
  server's monitor of the default output (`pulsesrc
  device=@DEFAULT_MONITOR@`, PulseAudio or PipeWire's PulseAudio service)
  made into 20 ms Opus packets by GStreamer, while the viewer has Sound on.
  A Wayland session (`phonehost/linuxportal.rs`) goes through the desktop's
  portal instead of X11: ScreenCast and RemoteDesktop together (the `ashpd`
  crate), the monitor as a PipeWire stream read by GStreamer's `pipewiresrc`
  into the same encoder, input as Linux key and button codes, typed text as
  keysyms. The desktop asks the person at the computer the first time; the
  restore token it gives back is kept in the host folder
  (`wayland-screen-token.txt`) so it need not ask again. See
  [docs/linux-host.md](../docs/linux-host.md).
  The page is `ui/phone.html`, reworded for a computer as it is shown.
- **Clipboard.** Text copied on Linux goes to the PC as it is copied (the
  clipboard is looked at twice a second) and the PC's text comes back. Copies
  marked `x-kde-passwordManagerHint` (KeePassXC and others) are held back.
  Pictures and files do not cross to or from Linux yet.
- **Updates.** The release has one file per kind of build: an AppImage
  replaces itself where it is and starts again; a `.deb` is installed with
  `pkexec dpkg -i`, which asks for an administrator's password.

To build, on Ubuntu 22.04 or later:

```sh
sudo apt install libwebkit2gtk-4.1-dev build-essential curl wget file pkg-config nasm \
  libssl-dev libxdo-dev libayatana-appindicator3-dev librsvg2-dev \
  gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-libav
cd client && npm ci && npx tauri build      # .deb and AppImage in src-tauri/target/release/bundle
```

## Updates

The app updates itself from the project's GitHub releases
(`src-tauri/src/update.rs`). Each release carries an `update.json` listing the
version and one file per platform with its SHA-256, and an `update.json.sig`
signed with the project's Ed25519 key. The matching public key is compiled in
(`src-tauri/update-key.txt`), so only a release signed with that key is ever
offered or installed, whatever server answers, and the download is checked
against the signed SHA-256 before it runs. Windows runs the new MSI (which
asks for administrator approval); Android hands the APK to the system
installer (which asks first); Linux is described above. The machine list shows the version, checks once
a day unless turned off, and offers an update when one is newer.

A build with an empty `update-key.txt` has no updater (it just shows its
version), so a fork works without setting anything up.

## Releasing (GitHub Actions)

Releases are built and signed by `.github/workflows/release.yml` when a
`v1.2.3` tag is pushed. One-time setup, from the repository root with the `gh`
CLI signed in:

```powershell
pwsh tools/setup-release.ps1
```

That makes the update signing key (its public half goes in
`update-key.txt`, which you commit) and an Android release keystore, and puts
three secrets in the repository: `UPDATE_SIGNING_KEY`, `ANDROID_KEYSTORE_B64`
and `ANDROID_KEYSTORE_PASSWORD`. Keep the private keys it leaves somewhere
safe and offline, then delete them from the PC. Whoever holds the update key
can publish updates every installed copy will accept; if it is lost, those
copies can't be updated by this route again. Then:

```powershell
git tag v0.2.0
git push origin v0.2.0
```

The workflow builds the Windows host, the MSI and the APK, signs the update
description with `tools/sign-update.mjs`, and attaches everything to the
release. The APK is signed with your own keystore (not the debug key), so it
installs cleanly and can be updated over.

Every push to `main` runs the same build and tests without signing or
publishing anything. That is the check that `main` still builds, and it is
also what keeps releases quick: the compiled dependencies are cached from
`main`, and a tag's build reuses them. (GitHub drops a cache nobody has used
for a week, so the first build after a quiet spell is a slow one.)

## Before you publish a build

- **App ID** `io.github.benmprojects.owndesk` (in `tauri.conf.json`); a fork
  should use its own.
- **Icon:** `icon-source.png`, drawn by `make-icon.py` (see its header for
  regenerating every size, including Android's adaptive icon).
- **Signing:** set up the keys as under Releasing. Built by hand without them,
  the MSI and APK are unsigned (Windows SmartScreen and Android warn), and the
  APK is signed with this PC's debug key.

## Not yet

- Going through a rendezvous server from a browser (the app only).
- Discovering hosts on the tailnet and LAN (pairing still needs the QR code).
- App windows on Android (it keeps one viewer and switches between windows).
- On Linux as a host: single app windows, the lock screen, running without
  the app open, and on Wayland more than one monitor at a time. As an app: pictures and files on the
  clipboard.
- Copying folders by drag and drop or copy and paste (the file manager
  copies them).
