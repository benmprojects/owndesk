# The terminal viewer (`owndesk-term`)

See and control your PCs from a terminal: over SSH to a server, in a
terminal you already have open, or on a computer without a desktop. It is the
OwnDesk app without its window: the same pairing, sign-in and encryption, and
the same permissions on the PC.

## Get it

From [Releases](https://github.com/benmprojects/owndesk/releases):
`owndesk-term_<version>_x64.exe` for Windows, `owndesk-term_<version>_x86_64-linux`
for Linux (make it executable: `chmod +x`). It's one file; put it anywhere
on your path.

On a computer with the OwnDesk app, **the PCs paired in the app are already
there**: the terminal viewer uses the app's saved PCs and this device's key.
Elsewhere, pair first:

```sh
owndesk-term pair "<the pairing link the PC shows>"
```

## Use it

```sh
owndesk-term                        # the PCs this device is paired with
owndesk-term windows BUDGET-PC      # its screens and windows
owndesk-term BUDGET-PC              # connect (view only)
owndesk-term BUDGET-PC --screen 2 --control
```

A PC is named by its name, the start of its name, or the start of its id.

| Option | What it does |
| :--- | :--- |
| `--screen N` | Open screen (or window) N from the `windows` list; 1 is the first |
| `--window TEXT` | Open the window whose title contains TEXT |
| `--control` | Send keys and the mouse from the start (otherwise view only) |
| `--quality Q` | `saver` (the default here), `balanced` or `best` |
| `--graphics G` | `auto` (the default), `kitty`, `sixel` or `blocks` |
| `--fps N` | Draw at most N pictures a second |
| `--cell WxH` | The terminal's character cell in pixels, if pictures come out the wrong size |

## Keys

**View only:** `q` quit · `c` control on · `n` / `p` next or previous screen
· `1`–`9` that screen · `r` redraw · `h` help.

**Control on:** every key goes to the PC. Press **Ctrl+]** first for the
keys above (so Ctrl+], then `c`, turns control off again). Typing goes as
text, so the right characters arrive whatever either keyboard's layout;
Ctrl and Alt combinations go as key presses. With control on, the mouse
works too, where the terminal reports it (clicks, dragging, the wheel).

## How the picture is drawn

The viewer picks what the terminal can show:

| Terminal | Drawn with | Looks like |
| :--- | :--- | :--- |
| kitty, WezTerm, Ghostty | Kitty graphics | The real picture, in full colour |
| Windows Terminal 1.22 and later, foot, mlterm | Sixel | The real picture, in 240 colours |
| Anything else with 24-bit colour | Half blocks | Two coloured pixels per character: rough, but it works everywhere, even over a slow SSH link |

The picture fits the terminal window and keeps its shape; make the window
bigger (or the font smaller) for more detail. Sound isn't played.

## Good to know

- The viewer is a device of its own only if you pair it separately; using
  the app's pairings, the PC sees it as this device (the same name and
  permissions), and its sessions are in the PC's log like any other.
- The default quality is **Data saver**: a terminal shows less detail than
  a window, and it keeps the decoding light. `--quality best` for more.
- If a PC asks first (no unattended access), someone at the PC has 30
  seconds to allow it, as with the app.
- Through a rendezvous server it works the same as the app does.
