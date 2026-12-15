# Picture quality

The viewer can ask a Windows PC for one of three picture settings:

| Setting | Frames a second | Bit rate (while the picture is busy) | For |
|---|---|---|---|
| **Data saver** | 15 | about 1.5 Mbit/s | mobile data |
| **Balanced** (the default) | 30 | about 6 Mbit/s | most connections |
| **Best** | up to 60 | about 15 Mbit/s | a fast local network or Tailscale |

Much less is sent when little changes on screen, whichever is picked.

## Changing it

- In the **Link check** window (the **Link** button while streaming, or
  **Link check** on the app's main window), under **Picture quality**.
- On a phone: **More → Picture quality**.

The choice is remembered for each PC on this device, and every OwnDesk window
of that PC follows it. During a session it takes effect within a second,
without reconnecting: the picture pauses briefly while the PC starts its
capture and encoder again. **Link check** shows the setting in use, and the
frame rate and bit rate the PC is aiming for.

## When Best can't do 60

Every frame is converted to the encoder's colour format on the PC's
processor before the graphics card encodes it, so 60 frames a second depends
on the size of the picture. On the PC this was tested on, the conversion took
about 5 ms for 1920×1080, 9 ms for 2560×1440, 12 ms for 3440×1440 and 22 ms
for 3840×2160, against 16.7 ms per frame at 60. So:

- On that PC (with a graphics card encoder) Best kept 60 for a 2560×1440
  screen and a window of that size, and went down to 30 for a 3440×1440
  screen. A 4K screen won't get 60.
- If a frame's work keeps taking more than about four-fifths of its time,
  the PC goes down to 30 frames a second for the rest of that stream (still
  with Best's bit rate). Picking Best again tries 60 again.
- A PC without a usable graphics card encoder (OpenH264 on the processor)
  stays at 30: 60 would take cores from the person using the PC.

Link check says so when this happens.

## Other hosts

Android phones and Linux computers accept the setting and ignore it: they
keep their usual picture. So does a PC with an older OwnDesk. The viewer
says "This host has no picture quality settings" if you change it there.
An older viewer never sends a setting, and gets Balanced.

## For developers

- `POST /api/session` takes an optional `"quality": "saver" | "balanced" | "best"`.
  Missing or unknown means Balanced. Under the service, the LocalSystem
  helper passes it on to the window helper.
- During a session the viewer sends `{"t":"quality","q":"best"}` on the data
  channel (a view-only device may too). The host stops the capture and
  encoder, starts new ones at the new setting (the first frame is a
  keyframe; the connection and video track stay), and answers
  `{"t":"quality","q":…,"fps":…,"kbps":…}`, with `"why"` if it had to keep the
  old setting. Hosts that don't know the message ignore it.
- `{"t":"info"}` carries `quality`, `quality_fps` (the setting's rate),
  `target_fps` (the rate the PC is keeping up with now) and `target_kbps`.
- The settings and the 60-to-30 rule are in `src/quality.rs`. A hardware
  encoder could take a new bit rate while running, but not a new frame rate,
  and every setting has its own frame rate, so a change always builds a new
  encoder. The graphics card encoder is built with its mean bit rate set to
  the setting's rate and its peak at one and a half times that; its finest
  quantiser stays at 18, so Best's extra bits go to moving pictures rather
  than to a still screen that is already sharp.
