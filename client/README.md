# The OwnDesk app

A desktop app for connecting to paired OwnDesk hosts. It is built with Tauri 2:
a Rust core plus the system WebView2.

## What it does

- **Machine list.** Shows every paired PC with its online or offline status
  (checked every 20 s, trying all its addresses at once), its permissions and
  when you last connected. From each card you can connect, rename or forget it.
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

## On a phone

The viewer uses a phone layout on touch screens:

- **Top capsule:** the current window. Tap it to switch windows or open the
  app library; swipe it left or right for the next or previous window.
- **Dock:** touch mode (Touch scroll, Trackpad, Direct touch), layout (Fit to
  phone or Original), keyboard, right-click (the next tap right-clicks) and
  More (view density, zoom to fit, full screen, disconnect).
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
- **Files to the PC:** drop files on the window (Windows), **Send files** on
  the toolbar, or **More → Send files to PC** on a phone. They land in the
  PC's Downloads folder and on its clipboard, ready to paste into a folder.
- **Files from the PC:** copy them in Explorer on the PC, then choose **Get**
  in the viewer. Windows saves them in Downloads; a phone asks where.
- Nothing moves while the PC is locked or at the sign-in screen.

## Sound and screens

- **Sound** is off until you turn it on: **Sound off/on** on the main window's
  toolbar or the streaming toolbar, or **More → Sound** on a phone. It holds for
  every OwnDesk window on this device. A screen plays everything the PC
  plays; an app window plays only that app. The PC's own speakers keep playing.
- **Screens:** on a full-desktop PC, **Next screen** (or Ctrl+Alt+Right and
  Ctrl+Alt+Left) cycles through All screens and each monitor. On a phone,
  swipe the top bar.

## Link check

**Link** on the toolbar (or **Link check** on the main window, Ctrl+Alt+L, or
**More → Check the link** on a phone) measures the connection for 5 seconds
and explains it in plain words: which network, delay, steadiness, lost
packets, frame rate and picture quality, with an overall verdict. The last 20
checks for each PC are kept on this device under **Earlier checks**.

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

## Before you publish a build

- **App ID** `io.github.benmprojects.owndesk` (in `tauri.conf.json`); a fork
  should use its own.
- **Icon:** a placeholder (`icon-source.png`; run `npx tauri icon <png>` to
  replace the set).
- **Code signing:** the MSI and APK are unsigned, so Windows SmartScreen and
  Android warn when they are installed by hand.

## Not yet

- Discovering hosts on the tailnet and LAN (pairing still needs the QR code).
- App windows on Android (it keeps one viewer and switches between windows).
- Copying folders (files only, for now).
- Ctrl+Alt+Del, and keys Windows keeps for itself (Win, Alt+Tab).
