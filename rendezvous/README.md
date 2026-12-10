# OwnDesk rendezvous server

An optional Cloudflare Worker that lets your devices reach your hosts from
other networks without Tailscale. You deploy it to **your own** Cloudflare
account; there is no shared public server.

## What it does, and what it can't

- Each host keeps one WebSocket open to the server ("I am here").
- A device asks the server for a host. The server tells the host, the host
  opens a second WebSocket, and the server passes bytes between the two.
- Those bytes are the same HTTPS connection the device makes on the local
  network, pinned to the host's certificate. The server sees only ciphertext.
  It cannot read or change what passes, and it cannot pretend to be a host:
  the device would reject its certificate. Pairing, sign-in and permissions
  are checked by the host, exactly as on the local network.
- It hands out the STUN address, and TURN relay addresses if you set a TURN
  key, that the video connection uses. Video does not go through the Worker.

What it does learn: when your devices connect, their IP addresses, and how
much data passes. Nothing is logged by the Worker (`observability` is off in
`wrangler.jsonc`); Cloudflare's own account analytics still count requests.

The **server key** keeps other people from using your Cloudflare account. It
is given to every host and paired device, so treat it as a shared secret for
your own devices, not as what protects your PC. If it leaks, the worst someone
can do is use up your free quota or keep a host from being found; change it
with `-NewKey` below.

## Deploy

You need a Cloudflare account (the free plan is enough) and Node.js. From the
repository root:

```powershell
pwsh tools/setup-rendezvous.ps1
```

It signs you in to Cloudflare in the browser, deploys the Worker, makes a
random server key and stores it as the `OWNDESK_KEY` secret, checks the
deployed server end to end, and prints the address and key with the command
to run on each host.

By hand, the same thing is:

```powershell
cd rendezvous
npm install
npx wrangler login
npx wrangler deploy
npx wrangler secret put OWNDESK_KEY     # 16 to 128 letters, digits, - or _
```

Then on each host:

```powershell
& "C:\Program Files\OwnDesk\owndesk.exe" rendezvous set https://owndesk-rendezvous.<you>.workers.dev <key>
```

and on a phone, **This phone** > **Away from home**.

## The relay (TURN), optional

Video goes straight between the two devices when their networks allow it.
Most mobile data connections and some office networks don't. For those,
Cloudflare's TURN service can relay the (still end-to-end encrypted) video.
It is a metered service on your account: check
[Cloudflare's current pricing](https://developers.cloudflare.com/realtime/turn/)
before turning it on.

1. In the Cloudflare dashboard: **Realtime** > **TURN Server** > create a
   key. Note the key ID and the secret (the secret is shown once).
2. Run the setup script with `-Relay` and paste the two values when asked:

   ```powershell
   pwsh tools/setup-rendezvous.ps1 -Relay
   ```

   (By hand: `npx wrangler secret put TURN_KEY_ID` and
   `npx wrangler secret put TURN_KEY_API_TOKEN`.)

Without a TURN key the server hands out STUN only, and a connection that
can't be made directly fails with a message.

To see which path a session took, use **Link check** in the app: it says
"directly" or "through a relay".

## Changing the key, or removing the server

```powershell
pwsh tools/setup-rendezvous.ps1 -NewKey     # then `rendezvous set` again on each host
```

Paired devices pick the new key up the next time they connect to a host
directly. To stop using a server, run `owndesk rendezvous off` on each host
(and **Turn off** on the phone), then `npx wrangler delete` in this folder.

## Limits on the free plan

Cloudflare's free plan limits Workers and Durable Objects by requests per
day. OwnDesk is sparing: a host's keep-alive costs very little, the
machine list asks about an away host at most once a minute, and each API call
through the server costs a few requests. File transfers and the clipboard go
through the Worker too when you are away, so very large transfers are better
done on the local network or Tailscale. See Cloudflare's
[Durable Objects pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/)
for the current figures.

## Develop and test

```powershell
cd rendezvous
npm install
"OWNDESK_KEY=dev-key-0123456789abcdef" | Set-Content .dev.vars -NoNewline
npx wrangler dev --port 18787
node test.mjs                           # in another terminal
```

`test.mjs` checks the server alone. To take a real host and device through a
local server, see "Testing the rendezvous route" in
[../client/README.md](../client/README.md).
