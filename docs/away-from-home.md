# Away from home: your own rendezvous server

How to reach your hosts from another network without Tailscale.

On the same network, or with Tailscale on both devices, nothing more is
needed. To reach a host from any other network (mobile data, another office)
without Tailscale, deploy the small server in [rendezvous/](../rendezvous/) to
your own Cloudflare account. The free plan is enough for personal use.

1. **Deploy it** (needs Node.js; it signs you in to Cloudflare in the
   browser):

   ```powershell
   pwsh tools/setup-rendezvous.ps1
   ```

   It prints the server's address and its key.
2. **Tell each host.** On a PC, in an administrator PowerShell:

   ```powershell
   & "C:\Program Files\OwnDesk\owndesk.exe" rendezvous set https://owndesk-rendezvous.<you>.workers.dev <key>
   & "C:\Program Files\OwnDesk\owndesk.exe" rendezvous      # shows whether it is connected
   ```

   On a phone: **This phone** > **Away from home**. If the phone is paired
   with a PC that already uses the server, one tap copies it across.
3. **Devices need nothing typed in.** A paired device learns the server the
   next time it connects to the host directly, and new pairing codes include
   it. After that, when no direct address answers, the app goes through the
   server and the machine list says "away from its network".

The video still goes straight between the two devices when their networks
allow it. Some networks (most mobile data, some offices) don't; for those the
setup script can add Cloudflare's TURN relay, which is metered on your
account (see [rendezvous/README.md](../rendezvous/README.md)). Without the
relay, such a connection fails with a message and Tailscale remains the way
through.
