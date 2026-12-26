# Security

How OwnDesk protects your devices, and what it can't protect against. To report a problem privately, see [SECURITY.md](../SECURITY.md).

- **Every device has its own key pair** (Ed25519). The PC keeps a list of
  paired devices; there is no shared password. On Windows the key is
  protected with DPAPI; on Android it is sealed with a key in the Android
  Keystore.
- **Pairing is by QR code** (or a pasted link) shown on the PC, with a
  one-time code that expires after 5 minutes. The code includes the PC's
  certificate fingerprint, and the app trusts only that certificate.
- **Each device has its own permissions:** view only or control, clipboard,
  files, and unattended access. Without unattended access, the person at the
  PC is asked to allow each connection (refused after 30 seconds). What they
  allow is that connection: a device that comes back more than two minutes
  after its last session ended is asked about again.
- **While connected,** a bar on the PC shows who is connected, with a
  Disconnect button. Disconnect ends every session of that device and signs it
  out. (A device with unattended access can sign in again: take that away, or
  remove the device, to keep it out.) A viewer whose connection was only lost
  tries again by itself for 15 minutes, but not after Disconnect, and never
  in a way that puts the question to the person at the PC.
- **Access ends with the session.** The clipboard and files work only while a
  session is open. Taking away control or unattended access, or removing a
  device, ends its sessions within a few seconds; turning a phone or Linux
  host off closes every connection to it.
- **Passwords you copy are held back.** Text that a password manager marks as
  private is not synced when it is copied, in either direction: it crosses
  only when you paste it into the picture (Ctrl+V, or **Paste to PC** on a
  phone) or choose **Copy it here** for one copied on the PC, which needs
  control and is logged. On the other side it is marked private too, so
  clipboard history and cloud sync leave it alone, and Windows takes it off
  the clipboard after a minute. This relies on the program that copied it:
  many password managers' browser extensions can't set the mark, and then
  the password syncs like any other text. Turn the clipboard permission off
  for a device that should never get it.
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
  viewer page says so. The app is not affected. **With Tailscale** you can
  close this gap: the PC can get a certificate browsers trust for its
  Tailscale name (`owndesk tailscale-cert on`, or **This PC** in the app).
  It is off by default because it makes that name public; see
  [tailscale-https.md](tailscale-https.md).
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
  which is compiled into the app. The download is checked when it arrives and
  again just before it is installed, and on Linux it is kept in a folder only
  you can open.

See [REMOTE-UNLOCK.md](../REMOTE-UNLOCK.md) for how the service reaches the lock
screen.
