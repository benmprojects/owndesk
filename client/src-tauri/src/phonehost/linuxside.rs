//! This computer's side of the host on Linux: what the Android side
//! (Bridge.kt, Streamer.kt, the Accessibility service) is to a phone.
//!
//! The session (`session.rs`) asks for things with the same commands it sends
//! a phone (`bridge::send`), and gets the same things back: H.264 pictures,
//! and events. Here they are carried out on an X11 screen:
//!
//! * the picture: the whole X screen (every monitor), read from the root
//!   window about 30 times a second, with the pointer drawn in, and made into
//!   H.264 by OpenH264 on the processor. A screen that has not changed sends
//!   nothing;
//! * input: the XTEST extension, as real key and button presses. Keys are
//!   pressed by their place on the keyboard, as on a PC; typed text by what
//!   it says, whatever the keyboard layout;
//! * the clipboard: text a viewer copies is offered as this screen's
//!   CLIPBOARD selection;
//! * files a viewer sends land in the Downloads folder;
//! * sound: what the computer plays (`linuxsound.rs`).
//!
//! A Wayland session shows an X11 program only the X11 programs, so there the
//! picture and input go through the desktop's portal instead
//! (`linuxportal.rs`), which asks the person at the computer first; the
//! picture is made into H.264 here all the same.
//!
//! It runs in the app, as the person signed in, so it sees what they see and
//! nothing else: no lock screen, and no other person's session.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Complexity, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType};
use openh264::formats::{BgraSliceU8, YUVBuffer};
use serde_json::{Value, json};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, ImageFormat, ImageOrder, PropMode, SelectionNotifyEvent, WindowClass,
    SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::bridge;

const FPS: u32 = 30;
const BITRATE: u32 = 6_000_000;

/// Why this computer cannot be shown, if it cannot (for the This computer
/// page, before the host is turned on).
pub fn usable() -> Result<(), String> {
    if super::linuxportal::wanted() {
        return super::linuxportal::usable();
    }
    if std::env::var_os("DISPLAY").is_none() {
        return Err("This computer has no X11 screen for OwnDesk to show (DISPLAY is not set).".into());
    }
    x11rb::connect(None).map(|_| ()).map_err(|e| format!("Could not reach this computer's screen: {e}"))
}

// ── commands from the session ──────────────────────────────────────────────

static RUNNING: AtomicBool = AtomicBool::new(false);
static KEY_WANTED: AtomicBool = AtomicBool::new(false);
/// Each start gets a number; a capture loop stops when it is no longer the latest.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Carries out one command (`{"op": …}`), as the Android side would.
pub fn handle(message: &Value) {
    match message["op"].as_str().unwrap_or("") {
        "start" => start(),
        "stop" => {
            RUNNING.store(false, Relaxed);
            GENERATION.fetch_add(1, Relaxed);
            release_everything();
            // "Lock when I disconnect": the last session has ended.
            if LOCK_AT_END.swap(false, Relaxed) {
                lock_screen();
            }
        }
        "lockend" => LOCK_AT_END.store(message["on"] == true, Relaxed),
        "keyframe" => KEY_WANTED.store(true, Relaxed),
        "state" => bridge::deliver_event(state()),
        "input" => {
            if let Err(e) = input(&message["e"]) {
                eprintln!("input: {e:#}");
            }
        }
        "clip" => {
            if let Some(text) = message["text"].as_str() {
                offer_text(text.to_string(), message["private"] == true);
            }
        }
        "sound" => super::linuxsound::set(message["on"] == true),
        "save" => {
            let id = message["id"].as_str().unwrap_or("").to_string();
            let saved = save(Path::new(message["path"].as_str().unwrap_or("")), message["name"].as_str().unwrap_or("file"));
            bridge::deliver_event(match saved {
                Ok(name) => json!({ "t": "saved", "id": id, "ok": true, "name": name }),
                Err(e) => json!({ "t": "saved", "id": id, "ok": false, "why": format!("{e:#}") }),
            });
        }
        // A phone's own: nothing to do on a computer.
        _ => {}
    }
}

/// What the viewer is told about this host. (Not `"t":"phone"`: that makes a
/// viewer show a phone's controls.)
pub fn state() -> Value {
    let (width, height) = *SIZE.lock().unwrap_or_else(|e| e.into_inner());
    json!({ "t": "computer", "mode": if RUNNING.load(Relaxed) { "live" } else { "idle" }, "width": width, "height": height })
}

static SIZE: Mutex<(u16, u16)> = Mutex::new((0, 0));

/// The size of the pictures being sent.
pub(super) fn picture_size() -> (u16, u16) {
    *SIZE.lock().unwrap_or_else(|e| e.into_inner())
}

static LOCK_AT_END: AtomicBool = AtomicBool::new(false);

/// Locks this session's screen, the way the desktop's own lock key does.
/// There is no one call for it: the login manager is asked first, then the
/// desktop's screen saver.
fn lock_screen() {
    let ran = |program: &str, arguments: &[&str]| {
        std::process::Command::new(program).args(arguments).status().is_ok_and(|status| status.success())
    };
    if !ran("loginctl", &["lock-session"]) && !ran("xdg-screensaver", &["lock"]) {
        eprintln!("lock when I disconnect: this desktop gave no way to lock the screen");
    }
}

fn start() {
    if RUNNING.swap(true, Relaxed) {
        KEY_WANTED.store(true, Relaxed);
        return;
    }
    let generation = GENERATION.fetch_add(1, Relaxed) + 1;
    KEY_WANTED.store(true, Relaxed);
    let spawned = std::thread::Builder::new().name("owndesk-screen".into()).spawn(move || {
        let shown = if super::linuxportal::wanted() { super::linuxportal::run(generation) } else { capture(generation) };
        if let Err(e) = shown {
            eprintln!("screen: {e:#}");
            bridge::deliver_event(json!({ "t": "notice", "s": format!("This computer's screen could not be shown: {e:#}") }));
        }
        if GENERATION.load(Relaxed) == generation {
            RUNNING.store(false, Relaxed);
        }
    });
    if spawned.is_err() {
        RUNNING.store(false, Relaxed);
    }
}

/// Whether the screen started as `generation` should still be shown.
pub(super) fn current(generation: u64) -> bool {
    RUNNING.load(Relaxed) && GENERATION.load(Relaxed) == generation
}

// ── the picture ──────────────────────────────────────────────────────

/// Whether any of the units in H.264 (Annex B) data starts a key picture.
fn is_key(data: &[u8]) -> bool {
    data.windows(4).any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && w[3] & 31 == 5)
}

/// Draws the pointer into a picture (BGRX, `width` across). `image` is
/// `cursor_width` across, each pixel ARGB with the colours already scaled by
/// the alpha; `(left, top)` is where its corner goes, and may be off the picture.
fn draw_pointer(picture: &mut [u8], width: usize, height: usize, image: &[u32], cursor_width: usize, left: i32, top: i32) {
    if cursor_width == 0 {
        return;
    }
    for (row, line) in image.chunks_exact(cursor_width).enumerate() {
        let y = top + row as i32;
        if y < 0 || y as usize >= height {
            continue;
        }
        for (column, &pixel) in line.iter().enumerate() {
            let x = left + column as i32;
            let alpha = pixel >> 24;
            if x < 0 || x as usize >= width || alpha == 0 {
                continue;
            }
            let at = (y as usize * width + x as usize) * 4;
            let Some(under) = picture.get_mut(at..at + 3) else { continue };
            for (channel, shift) in [(0usize, 0u32), (1, 8), (2, 16)] {
                let over = (pixel >> shift) & 255;
                under[channel] = (over + u32::from(under[channel]) * (255 - alpha) / 255).min(255) as u8;
            }
        }
    }
}

fn capture(generation: u64) -> Result<()> {
    let (conn, screen) = x11rb::connect(None).context("could not reach the X11 screen")?;
    let setup = conn.setup();
    let root = setup.roots.get(screen).ok_or_else(|| anyhow!("the X11 screen was not found"))?.root;
    let depth = setup.roots[screen].root_depth;
    let bits = setup.pixmap_formats.iter().find(|f| f.depth == depth).map_or(0, |f| f.bits_per_pixel);
    if bits != 32 || setup.image_byte_order != ImageOrder::LSB_FIRST || depth < 24 {
        bail!("this screen's colour format is not one OwnDesk reads ({depth} bits deep, {bits} per pixel)");
    }
    // The pointer is not part of what the screen gives back; it is asked for
    // separately and drawn in, where the X server can say what it looks like.
    let pointer_known = conn.xfixes_query_version(4, 0).ok().and_then(|c| c.reply().ok()).is_some();

    let mut pictures = Pictures::new();
    let period = Duration::from_micros(1_000_000 / u64::from(FPS));
    let mut next = Instant::now();
    let mut failures = 0u32;
    while current(generation) {
        let now = Instant::now();
        if now < next {
            std::thread::sleep(next - now);
        }
        next = (next + period).max(Instant::now());

        // The screen's size can change under us (a monitor plugged in, a new
        // resolution): ask each time. H.264 wants even sizes.
        let geometry = conn.get_geometry(root)?.reply()?;
        let (width, height) = (usize::from(geometry.width) & !1, usize::from(geometry.height) & !1);
        if width < 16 || height < 16 {
            bail!("the screen is too small to show");
        }
        let image = match conn.get_image(ImageFormat::Z_PIXMAP, root, 0, 0, width as u16, height as u16, !0)?.reply() {
            Ok(image) => image,
            // Mid-change the old size can be refused; the next try has the new one.
            Err(e) => {
                failures += 1;
                if failures > 60 {
                    return Err(e).context("the screen could not be read");
                }
                continue;
            }
        };
        failures = 0;
        let mut picture = image.data;
        if picture.len() < width * height * 4 {
            continue;
        }
        picture.truncate(width * height * 4);
        if pointer_known
            && let Ok(pointer) = conn.xfixes_get_cursor_image()?.reply()
        {
            let (left, top) = (i32::from(pointer.x) - i32::from(pointer.xhot), i32::from(pointer.y) - i32::from(pointer.yhot));
            draw_pointer(&mut picture, width, height, &pointer.cursor_image, usize::from(pointer.width), left, top);
        }
        pictures.show(picture, width, height)?;
    }
    Ok(())
}

/// Makes the screen's pictures into H.264 for the session, from X11 or from
/// a Wayland desktop's portal alike.
pub(super) struct Pictures {
    encoder: Option<(Encoder, YUVBuffer, usize, usize)>,
    /// The last picture sent, to tell whether the screen has changed.
    shown: Vec<u8>,
    started: Instant,
}

impl Pictures {
    pub(super) fn new() -> Pictures {
        Pictures { encoder: None, shown: Vec::new(), started: Instant::now() }
    }

    /// Sends a picture (BGRX, `width` by `height`, both even) if it differs
    /// from the last one or the viewer asked for a key picture.
    pub(super) fn show(&mut self, picture: Vec<u8>, width: usize, height: usize) -> Result<()> {
        let resized = self.encoder.as_ref().is_none_or(|(_, _, w, h)| (*w, *h) != (width, height));
        let key = KEY_WANTED.swap(false, Relaxed) || resized;
        let changed = resized || picture != self.shown;
        if !changed && !key {
            return Ok(());
        }
        if resized {
            *SIZE.lock().unwrap_or_else(|e| e.into_inner()) = (width as u16, height as u16);
            let config = EncoderConfig::new()
                .bitrate(BitRate::from_bps(BITRATE))
                .max_frame_rate(FrameRate::from_hz(FPS as f32))
                .rate_control_mode(RateControlMode::Bitrate)
                .usage_type(UsageType::CameraVideoRealTime)
                .complexity(Complexity::Low)
                .skip_frames(false);
            let made = Encoder::with_api_config(OpenH264API::from_source(), config).map_err(|e| anyhow!("could not start the H.264 encoder: {e}"))?;
            let buffer = YUVBuffer::from_bgra8_source(BgraSliceU8::new(&picture, (width, height)));
            self.encoder = Some((made, buffer, width, height));
        }
        let Some((h264, buffer, _, _)) = self.encoder.as_mut() else { return Ok(()) };
        if changed && !resized {
            buffer.read_bgra8(BgraSliceU8::new(&picture, (width, height)));
        }
        if key {
            h264.force_intra_frame();
        }
        let data = h264.encode(buffer).map_err(|e| anyhow!("the H.264 encoder failed: {e}"))?.to_vec();
        self.shown = picture;
        if !data.is_empty() {
            bridge::deliver_frame(self.started.elapsed().as_micros() as u64, is_key(&data), data);
        }
        Ok(())
    }

    /// A screen that only sends pictures when it changes (Wayland) still has
    /// to answer a viewer's request for a key picture: the last one again.
    pub(super) fn answer_key_request(&mut self) -> Result<()> {
        let Some((width, height)) = self.encoder.as_ref().map(|(_, _, w, h)| (*w, *h)) else { return Ok(()) };
        if KEY_WANTED.load(Relaxed) {
            self.show(self.shown.clone(), width, height)?;
        }
        Ok(())
    }
}

/// How many wheel notches to turn now: `amount` keeps what is left over
/// (a part of a notch) for next time. The viewer counts 100 to a notch.
pub(super) fn notches(amount: &mut f64, delta: f64) -> i32 {
    const NOTCH: f64 = 100.0;
    *amount += delta;
    let whole = (*amount / NOTCH).trunc();
    *amount -= whole * NOTCH;
    (whole as i32).clamp(-20, 20)
}

// ── input ────────────────────────────────────────────────────────────

struct Injector {
    conn: RustConnection,
    root: u32,
    /// X key codes held down (so they can be let go when a session ends).
    held: Vec<u8>,
    buttons: Vec<u8>,
    /// Part of a wheel notch not yet turned, across and down.
    wheel: (f64, f64),
    /// A spare key given a character the keyboard doesn't have, and which.
    borrowed: Option<(u8, u32)>,
}

static INJECTOR: Mutex<Option<Injector>> = Mutex::new(None);

const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION: u8 = 6;
const SHIFT_LEFT: u8 = 42 + 8;

/// The key at a place on the keyboard, as X numbers it (the kernel's number
/// plus 8, on every Linux desktop). `code` is the browser's name for the place.
pub(crate) fn key_at(code: &str) -> Option<u8> {
    let kernel: u8 = match code {
        "Escape" => 1,
        "Digit1" => 2,
        "Digit2" => 3,
        "Digit3" => 4,
        "Digit4" => 5,
        "Digit5" => 6,
        "Digit6" => 7,
        "Digit7" => 8,
        "Digit8" => 9,
        "Digit9" => 10,
        "Digit0" => 11,
        "Minus" => 12,
        "Equal" => 13,
        "Backspace" => 14,
        "Tab" => 15,
        "KeyQ" => 16,
        "KeyW" => 17,
        "KeyE" => 18,
        "KeyR" => 19,
        "KeyT" => 20,
        "KeyY" => 21,
        "KeyU" => 22,
        "KeyI" => 23,
        "KeyO" => 24,
        "KeyP" => 25,
        "BracketLeft" => 26,
        "BracketRight" => 27,
        "Enter" => 28,
        "ControlLeft" => 29,
        "KeyA" => 30,
        "KeyS" => 31,
        "KeyD" => 32,
        "KeyF" => 33,
        "KeyG" => 34,
        "KeyH" => 35,
        "KeyJ" => 36,
        "KeyK" => 37,
        "KeyL" => 38,
        "Semicolon" => 39,
        "Quote" => 40,
        "Backquote" => 41,
        "ShiftLeft" => 42,
        "Backslash" => 43,
        "KeyZ" => 44,
        "KeyX" => 45,
        "KeyC" => 46,
        "KeyV" => 47,
        "KeyB" => 48,
        "KeyN" => 49,
        "KeyM" => 50,
        "Comma" => 51,
        "Period" => 52,
        "Slash" => 53,
        "ShiftRight" => 54,
        "NumpadMultiply" => 55,
        "AltLeft" => 56,
        "Space" => 57,
        "CapsLock" => 58,
        "F1" => 59,
        "F2" => 60,
        "F3" => 61,
        "F4" => 62,
        "F5" => 63,
        "F6" => 64,
        "F7" => 65,
        "F8" => 66,
        "F9" => 67,
        "F10" => 68,
        "NumLock" => 69,
        "ScrollLock" => 70,
        "Numpad7" => 71,
        "Numpad8" => 72,
        "Numpad9" => 73,
        "NumpadSubtract" => 74,
        "Numpad4" => 75,
        "Numpad5" => 76,
        "Numpad6" => 77,
        "NumpadAdd" => 78,
        "Numpad1" => 79,
        "Numpad2" => 80,
        "Numpad3" => 81,
        "Numpad0" => 82,
        "NumpadDecimal" => 83,
        "IntlBackslash" => 86,
        "F11" => 87,
        "F12" => 88,
        "NumpadEnter" => 96,
        "ControlRight" => 97,
        "NumpadDivide" => 98,
        "PrintScreen" => 99,
        "AltRight" => 100,
        "Home" => 102,
        "ArrowUp" => 103,
        "PageUp" => 104,
        "ArrowLeft" => 105,
        "ArrowRight" => 106,
        "End" => 107,
        "ArrowDown" => 108,
        "PageDown" => 109,
        "Insert" => 110,
        "Delete" => 111,
        "Pause" => 119,
        "MetaLeft" => 125,
        "MetaRight" => 126,
        "ContextMenu" => 127,
        _ => return None,
    };
    Some(kernel + 8)
}

/// X's name (keysym) for a character.
pub(crate) fn keysym_of(c: char) -> u32 {
    match c {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        '\u{8}' => 0xff08,
        ' '..='~' | '\u{a0}'..='\u{ff}' => c as u32,
        _ => 0x0100_0000 + c as u32,
    }
}

impl Injector {
    fn open() -> Result<Injector> {
        let (conn, screen) = x11rb::connect(None).context("could not reach the X11 screen")?;
        let root = conn.setup().roots.get(screen).ok_or_else(|| anyhow!("the X11 screen was not found"))?.root;
        conn.xtest_get_version(2, 2)?.reply().context("this X11 screen does not take outside input (no XTEST extension)")?;
        Ok(Injector { conn, root, held: Vec::new(), buttons: Vec::new(), wheel: (0.0, 0.0), borrowed: None })
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<()> {
        self.conn.xtest_fake_input(kind, detail, 0, self.root, x, y, 0)?;
        Ok(())
    }

    /// The pointer to a place given as 0..1 across and down the picture.
    fn point(&self, x: f64, y: f64) -> Result<()> {
        let geometry = self.conn.get_geometry(self.root)?.reply()?;
        let (width, height) = (f64::from(geometry.width & !1), f64::from(geometry.height & !1));
        let at = |part: f64, whole: f64| (part.clamp(0.0, 1.0) * whole).round().min(whole - 1.0).max(0.0) as i16;
        self.fake(MOTION, 0, at(x, width), at(y, height))
    }

    fn key(&mut self, code: u8, down: bool) -> Result<()> {
        if down {
            if !self.held.contains(&code) {
                self.held.push(code);
            }
        } else {
            self.held.retain(|held| *held != code);
        }
        self.fake(if down { KEY_PRESS } else { KEY_RELEASE }, code, 0, 0)
    }

    fn button(&mut self, button: u8, down: bool) -> Result<()> {
        if down {
            if !self.buttons.contains(&button) {
                self.buttons.push(button);
            }
        } else {
            self.buttons.retain(|held| *held != button);
        }
        self.fake(if down { BUTTON_PRESS } else { BUTTON_RELEASE }, button, 0, 0)
    }

    /// The wheel: X has no "this far", only notches, each a press of button
    /// 4 (up), 5 (down), 6 (left) or 7 (right).
    fn turn(&mut self, dx: f64, dy: f64) -> Result<()> {
        for (amount, delta, back, forth) in [(&mut self.wheel.1, dy, 4u8, 5u8), (&mut self.wheel.0, dx, 6, 7)] {
            let turned = notches(amount, delta);
            for _ in 0..turned.unsigned_abs() {
                let button = if turned > 0 { forth } else { back };
                self.conn.xtest_fake_input(BUTTON_PRESS, button, 0, self.root, 0, 0, 0)?;
                self.conn.xtest_fake_input(BUTTON_RELEASE, button, 0, self.root, 0, 0, 0)?;
            }
        }
        Ok(())
    }

    /// Types text by what it says. A character the keyboard has is typed
    /// with its own key (and Shift, if that is how it is made); one it does
    /// not have is lent a spare key for the moment.
    fn text(&mut self, text: &str) -> Result<()> {
        let setup = self.conn.setup();
        let (first, last) = (setup.min_keycode, setup.max_keycode);
        for c in text.chars() {
            let wanted = keysym_of(c);
            let map = self.conn.get_keyboard_mapping(first, last - first + 1)?.reply()?;
            let per = usize::from(map.keysyms_per_keycode).max(1);
            let found = map.keysyms.chunks(per).enumerate().find_map(|(n, names)| {
                let level = names.iter().take(2).position(|&name| name == wanted)?;
                Some((first + n as u8, level == 1))
            });
            let (code, shifted) = match found {
                Some(found) => found,
                None => {
                    // The last key no program has a use for.
                    let spare = match self.borrowed {
                        Some((code, _)) => code,
                        None => map
                            .keysyms
                            .chunks(per)
                            .enumerate()
                            .rev()
                            .find(|(_, names)| names.iter().all(|&name| name == 0))
                            .map(|(n, _)| first + n as u8)
                            .ok_or_else(|| anyhow!("no spare key to type {c:?} with"))?,
                    };
                    self.conn.change_keyboard_mapping(1, spare, per as u8, &vec![wanted; per])?;
                    self.borrowed = Some((spare, wanted));
                    // Programs have to hear about the new key before it is pressed.
                    self.conn.get_input_focus()?.reply()?;
                    std::thread::sleep(Duration::from_millis(15));
                    (spare, false)
                }
            };
            if shifted {
                self.fake(KEY_PRESS, SHIFT_LEFT, 0, 0)?;
            }
            self.fake(KEY_PRESS, code, 0, 0)?;
            self.fake(KEY_RELEASE, code, 0, 0)?;
            if shifted {
                self.fake(KEY_RELEASE, SHIFT_LEFT, 0, 0)?;
            }
        }
        if let Some((spare, _)) = self.borrowed.take() {
            self.conn.get_input_focus()?.reply()?;
            let map = self.conn.get_keyboard_mapping(spare, 1)?.reply()?;
            self.conn.change_keyboard_mapping(1, spare, map.keysyms_per_keycode, &vec![0; usize::from(map.keysyms_per_keycode)])?;
        }
        Ok(())
    }

    /// Lets go of everything held: a session that ends mid-press must not
    /// leave Ctrl or a mouse button down on this computer.
    fn release(&mut self) {
        for code in std::mem::take(&mut self.held) {
            let _ = self.fake(KEY_RELEASE, code, 0, 0);
        }
        for button in std::mem::take(&mut self.buttons) {
            let _ = self.fake(BUTTON_RELEASE, button, 0, 0);
        }
        let _ = self.conn.flush();
    }
}

fn release_everything() {
    if super::linuxportal::wanted() {
        return super::linuxportal::release();
    }
    if let Some(injector) = INJECTOR.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        injector.release();
    }
}

/// One of the viewer's input messages (`{"t":"mm","x":…}` and so on, as the
/// PC host takes them).
fn input(event: &Value) -> Result<()> {
    if super::linuxportal::wanted() {
        return super::linuxportal::input(event);
    }
    let mut guard = INJECTOR.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(Injector::open()?);
    }
    let injector = guard.as_mut().expect("just opened");
    let number = |name: &str| event[name].as_f64().unwrap_or(0.0);
    // Browser buttons: 0 left, 1 middle, 2 right. X: 1, 2, 3.
    let button = match event["b"].as_u64().unwrap_or(0) {
        1 => 2,
        2 => 3,
        _ => 1,
    };
    let done = match event["t"].as_str().unwrap_or("") {
        "mm" => injector.point(number("x"), number("y")),
        "md" => injector.point(number("x"), number("y")).and_then(|_| injector.button(button, true)),
        "mu" => injector.point(number("x"), number("y")).and_then(|_| injector.button(button, false)),
        "wh" => injector.point(number("x"), number("y")).and_then(|_| injector.turn(number("dx"), number("dy"))),
        "kd" | "ku" => match event["code"].as_str().and_then(key_at) {
            Some(code) => injector.key(code, event["t"] == "kd"),
            None => Ok(()),
        },
        "tx" => injector.text(event["s"].as_str().unwrap_or("")),
        _ => Ok(()),
    };
    let flushed = injector.conn.flush().map_err(anyhow::Error::from);
    // A broken connection (the X server went away) is opened afresh next time.
    if done.is_err() || flushed.is_err() {
        *guard = None;
    }
    done.and(flushed)
}

// ── the clipboard ────────────────────────────────────────────────────

static OFFER: Mutex<Option<Arc<Offer>>> = Mutex::new(None);

struct Offer {
    text: String,
    /// Marked for clipboard managers as a password, so they don't keep it.
    private: bool,
    withdrawn: AtomicBool,
}

/// Puts text on this screen's clipboard. On X11 that means answering, for as
/// long as nothing else is copied, whichever program asks to paste: a small
/// thread does, until another program takes the clipboard or newer text
/// replaces this.
pub(crate) fn offer_text(text: String, private: bool) {
    let offer = Arc::new(Offer { text, private, withdrawn: AtomicBool::new(false) });
    if let Some(earlier) = OFFER.lock().unwrap_or_else(|e| e.into_inner()).replace(Arc::clone(&offer)) {
        earlier.withdrawn.store(true, Relaxed);
    }
    let _ = std::thread::Builder::new().name("owndesk-clipboard".into()).spawn(move || {
        if let Err(e) = serve_clipboard(&offer) {
            eprintln!("clipboard: {e:#}");
        }
    });
}

fn serve_clipboard(offer: &Offer) -> Result<()> {
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots.get(screen).ok_or_else(|| anyhow!("the X11 screen was not found"))?.root;
    let atom = |name: &[u8]| -> Result<u32> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
    let (clipboard, targets, utf8, plain_utf8, plain) =
        (atom(b"CLIPBOARD")?, atom(b"TARGETS")?, atom(b"UTF8_STRING")?, atom(b"text/plain;charset=utf-8")?, atom(b"text/plain")?);
    let string: u32 = AtomEnum::STRING.into();
    let hint = atom(b"x-kde-passwordManagerHint")?;
    let mut kinds = vec![targets, utf8, plain_utf8, plain, string];
    if offer.private {
        kinds.push(hint);
    }
    let window = conn.generate_id()?;
    conn.create_window(0, window, root, -10, -10, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new())?;
    conn.set_selection_owner(window, clipboard, x11rb::CURRENT_TIME)?;
    conn.flush()?;
    if conn.get_selection_owner(clipboard)?.reply()?.owner != window {
        bail!("another program kept the clipboard");
    }
    loop {
        if offer.withdrawn.load(Relaxed) {
            break;
        }
        let Some(event) = conn.poll_for_event()? else {
            std::thread::sleep(Duration::from_millis(40));
            continue;
        };
        match event {
            Event::SelectionClear(_) => break,
            Event::SelectionRequest(request) => {
                // An old program gives no property to answer in: the target's own name is used.
                let property = if request.property == x11rb::NONE { request.target } else { request.property };
                let answered = if request.target == targets {
                    conn.change_property32(PropMode::REPLACE, request.requestor, property, AtomEnum::ATOM, &kinds)?;
                    true
                } else if offer.private && request.target == hint {
                    conn.change_property8(PropMode::REPLACE, request.requestor, property, request.target, b"secret")?;
                    true
                } else if [utf8, plain_utf8, plain, string].contains(&request.target) {
                    conn.change_property8(PropMode::REPLACE, request.requestor, property, request.target, offer.text.as_bytes())?;
                    true
                } else {
                    false
                };
                let notify = SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: request.requestor,
                    selection: request.selection,
                    target: request.target,
                    property: if answered { property } else { x11rb::NONE },
                };
                conn.send_event(false, request.requestor, EventMask::NO_EVENT, notify)?;
                conn.flush()?;
            }
            _ => {}
        }
    }
    let _ = conn.destroy_window(window);
    let _ = conn.flush();
    Ok(())
}

// ── files ────────────────────────────────────────────────────────────

/// Where a browser would put a download: the desktop's Downloads folder.
fn downloads() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into()));
    // `xdg-user-dir` knows a folder the person has renamed or translated.
    let asked = std::process::Command::new("xdg-user-dir").arg("DOWNLOAD").output().ok().filter(|o| o.status.success());
    let named = asked.map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim().to_string())).filter(|p| p.is_absolute() && *p != home);
    named.unwrap_or_else(|| home.join("Downloads"))
}

/// Moves a received file (`part`) into Downloads under `name`, or
/// `name (2)` and so on if that is taken. Returns the name it got.
fn save(part: &Path, name: &str) -> Result<String> {
    let folder = downloads();
    std::fs::create_dir_all(&folder).with_context(|| format!("could not make {}", folder.display()))?;
    let name = Path::new(name).file_name().and_then(|n| n.to_str()).filter(|n| !n.is_empty() && *n != "." && *n != "..").unwrap_or("file");
    let (stem, ending) = match name.rfind('.') {
        Some(at) if at > 0 => (&name[..at], &name[at..]),
        _ => (name, ""),
    };
    let target = std::iter::once(name.to_string())
        .chain((2..).map(|n| format!("{stem} ({n}){ending}")))
        .map(|candidate| folder.join(candidate))
        .find(|path| !path.exists())
        .expect("the numbers do not run out");
    // The same disk as a rule; across disks a move is a copy and a delete.
    if std::fs::rename(part, &target).is_err() {
        std::fs::copy(part, &target).with_context(|| format!("could not write {}", target.display()))?;
        let _ = std::fs::remove_file(part);
    }
    Ok(target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_found_by_their_place() {
        assert_eq!(key_at("KeyA"), Some(38));
        assert_eq!(key_at("Enter"), Some(36));
        assert_eq!(key_at("ArrowLeft"), Some(113));
        assert_eq!(key_at("F12"), Some(96));
        assert_eq!(key_at("MetaLeft"), Some(133));
        assert_eq!(key_at("NoSuchKey"), None);
    }

    #[test]
    fn characters_have_x_names() {
        assert_eq!(keysym_of('a'), 0x61);
        assert_eq!(keysym_of('é'), 0xe9);
        assert_eq!(keysym_of('€'), 0x0100_20ac);
        assert_eq!(keysym_of('\n'), 0xff0d);
    }

    #[test]
    fn the_wheel_turns_by_whole_notches_and_keeps_the_rest() {
        let mut amount = 0.0;
        assert_eq!(notches(&mut amount, 40.0), 0);
        assert_eq!(notches(&mut amount, 70.0), 1, "40 and 70 make one notch");
        assert_eq!(amount, 10.0);
        assert_eq!(notches(&mut amount, -310.0), -3);
        assert_eq!(notches(&mut amount, 1e9), 20, "a huge turn is held to 20 notches");
    }

    #[test]
    fn a_key_picture_is_told_from_the_rest() {
        assert!(is_key(&[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 9]));
        assert!(!is_key(&[0, 0, 0, 1, 0x41, 9, 9]));
    }

    #[test]
    fn the_pointer_is_drawn_over_the_picture_and_cut_at_its_edges() {
        // A 4 by 2 picture, all mid grey.
        let mut picture = vec![100u8; 4 * 2 * 4];
        // A 2 by 2 pointer: solid white, half-see-through red (already scaled), clear, solid blue.
        let pointer = [0xffff_ffff, 0x8080_0000, 0x0000_0000, 0xff00_00ff];
        draw_pointer(&mut picture, 4, 2, &pointer, 2, 3, 0);
        // Only the pointer's left column lands on the picture (x = 3); the right one is past the edge.
        assert_eq!(&picture[3 * 4..3 * 4 + 3], [255, 255, 255], "solid white replaces what was there");
        assert_eq!(&picture[(4 + 3) * 4..(4 + 3) * 4 + 3], [100, 100, 100], "a clear pixel leaves it alone");
        assert_eq!(&picture[0..3], [100, 100, 100], "the rest is untouched");
        let mut picture = vec![100u8; 4 * 2 * 4];
        draw_pointer(&mut picture, 4, 2, &pointer, 2, 0, 0);
        let mixed = &picture[4..7];
        assert_eq!(mixed[2], 177, "red over grey: 128, and 100 through the half that is clear");
        assert_eq!(mixed[0], 49, "and the grey shows through");
        draw_pointer(&mut picture, 4, 2, &pointer, 2, -5, -5);
    }

    #[test]
    fn a_received_file_gets_a_name_that_is_free() {
        let folder = std::env::temp_dir().join(format!("owndesk-save-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("Downloads")).unwrap();
        // SAFETY: tests in this module do not read HOME on other threads.
        unsafe { std::env::set_var("HOME", &folder) };
        for (n, expected) in [(1, "report.pdf"), (2, "report (2).pdf"), (3, "report (3).pdf")] {
            let part = folder.join(format!("part{n}"));
            std::fs::write(&part, b"x").unwrap();
            // A name with folders in it keeps only its last part.
            assert_eq!(save(&part, "../../report.pdf").unwrap(), expected);
            assert!(!part.exists());
        }
        let _ = std::fs::remove_dir_all(&folder);
    }
}
