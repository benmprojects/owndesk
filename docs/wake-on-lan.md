# Waking a sleeping PC (Wake-on-LAN)

When a PC is asleep, the app can wake it. A PC that doesn't answer shows
**Wake** on its card in the app's list. Press it, and the app says
"Waking Study PC… this can take a minute." and keeps checking for the PC for
about two and a half minutes. When the PC answers, it shows as online again,
ready to connect.

This works for Windows PCs that run the OwnDesk host, from the app on
Windows, Android and Linux. Phones can't be woken this way, and a Linux
computer's host doesn't offer it yet.

## How it works

- **The PC says how to wake it.** Each time a device signs in to the PC, the
  PC tells it the MAC address of each network card it is reachable on, and
  the network that card is on. Virtual adapters (Hyper-V, VirtualBox,
  VMware, Tailscale, VPNs, Bluetooth) are left out; a Hyper-V switch that
  shares the real card with Windows counts as that card. Only paired devices
  are told: the search for PCs on the network says nothing about it.
- **The app sends the "magic packet".** It is the standard Wake-on-LAN
  packet (six bytes of 0xFF, then the MAC address sixteen times), sent by UDP
  broadcast to port 9 on every network the device is on, and to the PC's own
  network's broadcast address. It carries nothing else, and a machine that
  isn't set up for it ignores it.
- **Away from home, another PC passes it on.** A broadcast doesn't cross the
  internet, so the app also asks another of your PCs on the sleeping PC's
  network, if one is awake, to send the packet there. That PC is reached as
  usual (directly, over Tailscale or through your rendezvous server). It
  must be paired with this device with **Control** and **Unattended** access,
  so nobody at it has to allow the request. It sends to its own networks
  only, a few times a minute at most, and writes each one to its audit log.
- **Connect to the PC once while it is on.** The app learns how to wake a PC
  when it signs in to it, so a PC paired before this version needs one
  connection first.

## Setting up the PC

Wake-on-LAN has to be turned on in up to three places. The names differ
between makers; these are the usual ones.

1. **The BIOS or UEFI settings** (a key such as Del, F2 or F10 as the PC
   starts): turn on *Wake on LAN*, *Power On By PCI-E*, *Resume by LAN* or
   similar. Turn off *ErP*, *EuP* or *Deep Sleep* if the PC has it: those
   cut power to the network card.
2. **The network card in Windows.** In Device Manager, open the network
   adapter (the wired one; Wi-Fi rarely wakes a PC), then:
   - on the **Power Management** tab, tick *Allow this device to wake the
     computer*, and *Only allow a magic packet to wake the computer* so other
     network traffic doesn't wake it;
   - on the **Advanced** tab, set *Wake on Magic Packet* to *Enabled*. If
     there is *Shutdown Wake-On-Lan* or *Wake from power off state*, enable
     that too.
3. **Fast startup**, if you want to wake the PC after shutting it down (not
   only from sleep): Windows' fast startup often leaves the network card
   off. In Control Panel > Power Options > *Choose what the power buttons
   do*, untick *Turn on fast startup*. Waking from sleep doesn't need this.

Use a wired connection: most PCs can't be woken over Wi-Fi. Laptops often
can't be woken on battery, or with the lid closed.

## When it doesn't wake

- The PC may be shut down or hibernating rather than asleep; see fast
  startup above, and the BIOS settings.
- The PC must stay plugged in to the same network, with the network card
  powered (the lights at its socket usually stay on while it sleeps).
- Away from home, another PC on the sleeping PC's network has to be awake,
  paired with this device with Control and Unattended access, and running
  this version of OwnDesk or later.
- Some networks don't pass broadcasts on, for example a guest Wi-Fi.

Code: `src/wol.rs` (the packet, shared with the app), `src/wake.rs` (which
adapters the PC reports, and `POST /api/wake`), and
`client/src-tauri/src/wake.rs` (sending it from the app).
