# A trusted certificate for browsers, over Tailscale

The OwnDesk app checks the PC's own certificate itself, so it is safe on any
network. A browser can't: the PC's certificate is self-signed, so the browser
shows a warning you have to click through, and can't tell the PC from someone
in the middle of the network.

If the PC and the browser's device are both on Tailscale, the PC can get a
real certificate for its Tailscale name from Tailscale (issued by Let's
Encrypt). A browser that opens `https://<pc>.<tailnet>.ts.net:8080/` then
checks it like any website's: no warning, and nobody in the middle can
pretend to be the PC.

## Before you turn it on

- **It makes the PC's Tailscale name public.** Every certificate is published
  in public Certificate Transparency logs, and the logs keep it for good.
  Anyone can then see that a machine called, say,
  `office-pc.tail1234.ts.net` exists. Not its address, and nothing that lets
  anyone reach it: the name works only inside your tailnet. It is off unless
  you turn it on for this reason.
- **HTTPS must be on for your tailnet:** in the Tailscale admin console, on
  the DNS page, turn on MagicDNS and HTTPS Certificates.
- **Windows host only,** with Tailscale installed on the PC. Phones and Linux
  computers as hosts don't offer it.

## Turn it on

In the app: **This PC > In a browser over Tailscale > Turn on**.

Or in an administrator PowerShell:

```powershell
& "C:\Program Files\OwnDesk\owndesk.exe" tailscale-cert on       # get a certificate and use it
& "C:\Program Files\OwnDesk\owndesk.exe" tailscale-cert          # the address to open, days left, problems
& "C:\Program Files\OwnDesk\owndesk.exe" tailscale-cert off      # stop, and delete the certificate
```

Turning it on asks Tailscale for the certificate straight away, which can
take up to a minute. If that fails (Tailscale not running, HTTPS off for the
tailnet), it says why and stays off. A running host starts using the
certificate within a few seconds; nothing needs restarting.

Then open `https://<pc>.<tailnet>.ts.net:8080/` in a browser on a device in
the same tailnet. `owndesk tailscale-cert` and the This PC page show the
exact address.

## Good to know

- **Pair the browser at that address.** A browser keeps its OwnDesk key per
  site, and to the browser the Tailscale name is a different site from the
  PC's IP address, so it needs pairing once more there. `owndesk pair` prints
  a second link for this ("Link for a browser over Tailscale").
- **Only that name gets the new certificate.** The app, and a browser opening
  the PC's IP address, still get the PC's own certificate, so paired apps
  keep working with nothing changed.
- **Renewal is automatic.** The certificates last 90 days. The host checks
  when it starts and once a day, and gets a new one when fewer than 30 days
  are left. If that fails it tries again every hour and writes a warning to
  the log.
- **Where it is kept:** `tailscale.crt` (the certificate) and `tailscale.key`
  (its key, sealed with DPAPI like the host's own key) in
  `%ProgramData%\owndesk`, which only Administrators and SYSTEM can open.
  Turning it off deletes both.
- **The log** (the Windows Application event log, source `owndesk`) records
  turning it on and off, each renewal, and each failure.
