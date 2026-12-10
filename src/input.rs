//! Turns viewer input events into real mouse and keyboard input on the host,
//! aimed at one window.
//!
//! Windows only delivers injected input to the foreground window, so a click
//! or key press first brings the streamed window to the front. That means the
//! host's desktop is "in use" while someone is controlling the app.

use serde::Deserialize;
use windows::Win32::Foundation::{HANDLE, HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MapVirtualKeyExW, SendInput, VIRTUAL_KEY, VK_CAPITAL, VK_MENU, VkKeyScanExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, IsIconic, IsWindow,
    SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_RESTORE, SW_SHOWNOACTIVATE, SetForegroundWindow, ShowWindow,
    ShowWindowAsync,
};

use crate::desktop::{Rect, SharedRect};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, GetThreadDesktop, GetUserObjectInformationW,
    OpenInputDesktop, SetThreadDesktop, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

/// An input event sent by the viewer over the data channel.
/// `x` and `y` are 0..1 across the streamed picture.
#[derive(Debug, Deserialize)]
#[serde(tag = "t")]
pub enum InputEvent {
    #[serde(rename = "mm")]
    Move { x: f64, y: f64 },
    #[serde(rename = "md")]
    Down { x: f64, y: f64, b: u8 },
    #[serde(rename = "mu")]
    Up { x: f64, y: f64, b: u8 },
    #[serde(rename = "wh")]
    Wheel { x: f64, y: f64, dx: f64, dy: f64 },
    #[serde(rename = "kd")]
    KeyDown { code: String },
    #[serde(rename = "ku")]
    KeyUp { code: String },
    /// Typed text, used by on-screen keyboards that don't report key codes.
    #[serde(rename = "tx")]
    Text { s: String },
    /// The viewer's window for this app was resized: make the app this many
    /// pixels wide and high. Ignored for the desktop.
    #[serde(rename = "rs")]
    Resize { w: f64, h: f64 },
    /// Fit the app to a phone: its shape, in the phone's logical pixels
    /// times the view density. Put back when the session ends (`appwin::fit`).
    #[serde(rename = "fit")]
    Fit { w: f64, h: f64 },
    /// Put a fitted app back as it was ("Original layout" on the phone).
    #[serde(rename = "unfit")]
    Unfit,
}

/// Makes window coordinates come back in real pixels on scaled displays.
pub fn init_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Pause after each Unicode packet so the app reads it before the next one.
const UNICODE_PACKET_PAUSE: std::time::Duration = std::time::Duration::from_millis(30);
/// Pause after each typed character, so a burst of text can't outrun the app.
const KEY_PAUSE: std::time::Duration = std::time::Duration::from_millis(5);
/// Pause before pressing or releasing Shift while typing text.
const MODIFIER_SETTLE_PAUSE: std::time::Duration = std::time::Duration::from_millis(30);
/// The shortest time a mouse button stays down. A phone tap arrives as down and
/// up in the same instant, and some apps ignore a click that short.
const MIN_BUTTON_HOLD: std::time::Duration = std::time::Duration::from_millis(40);
static LAST_PRESS: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

fn note_press() {
    if let Ok(mut last) = LAST_PRESS.lock() {
        *last = Some(std::time::Instant::now());
    }
}

/// Waits, if needed, so the button released next was held for `MIN_BUTTON_HOLD`.
fn hold_before_release() {
    let pressed = LAST_PRESS.lock().ok().and_then(|mut last| last.take());
    if let Some(left) = pressed.and_then(|at| MIN_BUTTON_HOLD.checked_sub(at.elapsed())) {
        std::thread::sleep(left);
    }
}

/// Starts a thread that applies viewer events to `hwnd` in order, and returns
/// the channel to feed it. The thread ends when every sender is dropped.
///
/// Input gets its own thread because typing text can pause between
/// characters, which must not stall the network tasks.
pub fn spawn_worker(hwnd: usize) -> std::sync::mpsc::Sender<InputEvent> {
    let (tx, rx) = std::sync::mpsc::channel::<InputEvent>();
    let _ = std::thread::Builder::new().name("owndesk-input".into()).spawn(move || {
        // Once someone at the PC moves a fitted window, stop fitting it.
        let mut backed_off = false;
        for event in rx {
            match event {
                InputEvent::Fit { w, h } => {
                    if !backed_off && !crate::appwin::fit(hwnd, w, h) {
                        backed_off = true;
                    }
                }
                InputEvent::Unfit => crate::appwin::unfit(hwnd),
                event => handle(hwnd, event),
            }
        }
        // The session has ended: put the window back if it was fitted.
        crate::appwin::unfit(hwnd);
    });
    tx
}

/// Starts a thread that applies viewer events to the whole console desktop,
/// and returns the channel to feed it. Used by the full-desktop / remote-unlock
/// path, where there is no single window — input goes to whatever has focus on
/// the current input desktop, which at the sign-in screen is the password box.
///
/// The thread follows the input desktop so that, when the PC locks, its input
/// reaches the secure sign-in desktop. It never types a stored password: it
/// relays the live keystrokes the person sends from the viewer.
///
/// `shown` is the desktop area the picture covers (one monitor, or all of
/// them), kept up to date by the capture, so clicks land where the viewer sees.
pub fn spawn_desktop_worker(shown: SharedRect) -> std::sync::mpsc::Sender<InputEvent> {
    let (tx, rx) = std::sync::mpsc::channel::<InputEvent>();
    let _ = std::thread::Builder::new().name("owndesk-desktop-input".into()).spawn(move || {
        // The desktop this thread is already on. SendInput works on it without
        // any change, so we only re-attach when the input desktop differs — a
        // no-op SetThreadDesktop to the desktop we are already on silently
        // stops SendInput from reaching the screen.
        let mut current = unsafe { thread_desktop_name() };
        let mut held: Option<HDESK> = None;
        for event in rx {
            // Never let one bad event (e.g. an odd state on the secure desktop)
            // panic this thread and take the host down with it.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                follow_input_desktop(&mut current, &mut held);
                let area = shown.lock().ok().and_then(|area| *area);
                handle_desktop(event, area);
            }));
        }
        if let Some(handle) = held {
            unsafe {
                let _ = CloseDesktop(handle);
            }
        }
    });
    tx
}

/// The name of the desktop handle `handle`, or "" if it can't be read.
pub(crate) unsafe fn desktop_name(handle: HANDLE) -> String {
    unsafe {
        let mut buffer = [0u16; 256];
        let mut needed = 0u32;
        match GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(buffer.as_mut_ptr() as *mut _),
            (buffer.len() * 2) as u32,
            Some(&mut needed),
        ) {
            Ok(()) => {
                let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
                String::from_utf16_lossy(&buffer[..end])
            }
            Err(_) => String::new(),
        }
    }
}

/// The name of the desktop the calling thread is currently on.
unsafe fn thread_desktop_name() -> String {
    unsafe {
        match GetThreadDesktop(GetCurrentThreadId()) {
            Ok(desk) => desktop_name(HANDLE(desk.0)),
            Err(_) => String::new(),
        }
    }
}

/// Moves this thread to the desktop currently receiving input, but only when it
/// differs from the one the thread is already on (e.g. after the PC locks and
/// input moves to the secure sign-in desktop).
fn follow_input_desktop(current: &mut String, held: &mut Option<HDESK>) {
    unsafe {
        let Ok(handle) = OpenInputDesktop(Default::default(), true, DESKTOP_ACCESS_FLAGS(0x1000_0000))
        else {
            return;
        };
        let name = desktop_name(HANDLE(handle.0));
        if name == *current {
            let _ = CloseDesktop(handle); // already on this desktop
            return;
        }
        let _ = SetThreadDesktop(handle);
        println!("input now following desktop '{name}'");
        *current = name;
        if let Some(old) = held.replace(handle) {
            let _ = CloseDesktop(old);
        }
    }
}

/// Applies one viewer event to the desktop, mapping 0..1 across the picture
/// onto `area`, the desktop area the picture shows.
fn handle_desktop(event: InputEvent, area: Option<Rect>) {
    unsafe {
        match &event {
            InputEvent::Move { x, y } => move_desktop(*x, *y, MOUSE_EVENT_FLAGS(0), 0, area),
            InputEvent::Down { x, y, b } => {
                let (flags, data) = button_flags(*b, true);
                move_desktop(*x, *y, flags, data, area);
                note_press();
            }
            InputEvent::Up { x, y, b } => {
                hold_before_release();
                let (flags, data) = button_flags(*b, false);
                move_desktop(*x, *y, flags, data, area);
            }
            InputEvent::Wheel { x, y, dx, dy } => {
                if *dy != 0.0 {
                    let delta = (-dy * 1.2).round().clamp(-2400.0, 2400.0) as i32;
                    move_desktop(*x, *y, MOUSEEVENTF_WHEEL, delta as u32, area);
                }
                if *dx != 0.0 {
                    let delta = (dx * 1.2).round().clamp(-2400.0, 2400.0) as i32;
                    move_desktop(*x, *y, MOUSEEVENTF_HWHEEL, delta as u32, area);
                }
            }
            InputEvent::KeyDown { code } => {
                if let Some((scan, extended)) = scancode(code) {
                    send_key(scan, extended, false);
                }
            }
            InputEvent::KeyUp { code } => {
                if let Some((scan, extended)) = scancode(code) {
                    send_key(scan, extended, true);
                }
            }
            InputEvent::Text { s } => send_text(s),
            InputEvent::Resize { .. } | InputEvent::Fit { .. } | InputEvent::Unfit => {} // not for the desktop
        }
    }
}

/// Moves the pointer to (x, y) — fractions of the streamed picture — and
/// applies `flags`. `area` is the desktop area the picture covers, in the same
/// physical pixels DXGI reports; until the capture has reported it, the main
/// monitor is assumed. The pointer is placed with the same virtual-desktop
/// absolute mapping the per-window path uses, which works across DPI scaling.
unsafe fn move_desktop(x: f64, y: f64, flags: MOUSE_EVENT_FLAGS, data: u32, area: Option<Rect>) {
    unsafe {
        let x = x.clamp(0.0, 1.0);
        let y = y.clamp(0.0, 1.0);
        let area = area.unwrap_or_else(|| Rect {
            left: 0,
            top: 0,
            width: GetSystemMetrics(SM_CXSCREEN),
            height: GetSystemMetrics(SM_CYSCREEN),
        });
        let px = area.left as f64 + x * (area.width - 1).max(0) as f64;
        let py = area.top as f64 + y * (area.height - 1).max(0) as f64;

        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN) as f64;
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN) as f64;
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN) as f64;
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN) as f64;
        if vw <= 1.0 || vh <= 1.0 {
            return;
        }
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ((px - vx) * 65535.0 / (vw - 1.0)).round() as i32,
                    dy: ((py - vy) * 65535.0 / (vh - 1.0)).round() as i32,
                    mouseData: data,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        SendInput(&[input], size_of::<INPUT>() as i32);
    }
}

/// Applies one viewer event to the window `hwnd`.
fn handle(hwnd: usize, event: InputEvent) {
    let hwnd = HWND(hwnd as *mut std::ffi::c_void);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        match event {
            InputEvent::Move { x, y } => {
                // Hovering must not steal focus from whoever is using the host.
                if owns_foreground(hwnd) {
                    move_to(hwnd, x, y, MOUSE_EVENT_FLAGS(0), 0);
                }
            }
            InputEvent::Down { x, y, b } => {
                if bring_to_front(hwnd) {
                    let (flags, data) = button_flags(b, true);
                    move_to(hwnd, x, y, flags, data);
                    note_press();
                }
            }
            InputEvent::Up { x, y, b } => {
                hold_before_release();
                if owns_foreground(hwnd) {
                    let (flags, data) = button_flags(b, false);
                    move_to(hwnd, x, y, flags, data);
                }
            }
            InputEvent::Wheel { x, y, dx, dy } => {
                if !owns_foreground(hwnd) {
                    return;
                }
                // Browsers report about 100 px per wheel notch; Windows uses 120.
                if dy != 0.0 {
                    let delta = (-dy * 1.2).round().clamp(-2400.0, 2400.0) as i32;
                    move_to(hwnd, x, y, MOUSEEVENTF_WHEEL, delta as u32);
                }
                if dx != 0.0 {
                    let delta = (dx * 1.2).round().clamp(-2400.0, 2400.0) as i32;
                    move_to(hwnd, x, y, MOUSEEVENTF_HWHEEL, delta as u32);
                }
            }
            InputEvent::KeyDown { code } => {
                if let Some((scan, extended)) = app_scancode(&code) {
                    if bring_to_front(hwnd) {
                        send_key(scan, extended, false);
                    }
                }
            }
            InputEvent::KeyUp { code } => {
                if let Some((scan, extended)) = app_scancode(&code) {
                    if owns_foreground(hwnd) {
                        send_key(scan, extended, true);
                    }
                }
            }
            InputEvent::Text { s } => {
                if bring_to_front(hwnd) {
                    send_text(&s);
                }
            }
            InputEvent::Resize { w, h } => crate::appwin::resize(hwnd.0 as usize, w, h),
            InputEvent::Fit { .. } | InputEvent::Unfit => {} // handled by the worker
        }
    }
}

/// Un-minimises `hwnd` without giving it focus, so it can be captured: Windows
/// sends no frames for a minimised window, which would leave the viewer with
/// no picture to click on. Asynchronous, so a hung app can't stall the caller.
pub fn restore_if_minimised(hwnd: usize) {
    let hwnd = HWND(hwnd as *mut std::ffi::c_void);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() && IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
        }
    }
}

/// True when the foreground window belongs to the same process as `hwnd`.
/// Comparing processes rather than handles keeps the app's own menus and
/// dialogs usable: they are separate windows of the same process.
unsafe fn owns_foreground(hwnd: HWND) -> bool {
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground == hwnd {
            return true;
        }
        if foreground.0.is_null() {
            return false;
        }
        let (mut target_pid, mut foreground_pid) = (0u32, 0u32);
        GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
        GetWindowThreadProcessId(foreground, Some(&mut foreground_pid));
        target_pid != 0 && target_pid == foreground_pid
    }
}

unsafe fn bring_to_front(hwnd: HWND) -> bool {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        if owns_foreground(hwnd) {
            return true;
        }
        // Windows refuses SetForegroundWindow from a background process unless
        // that process just produced input. An Alt tap satisfies the rule.
        let alt_down = key_input(VK_MENU, 0, KEYBD_EVENT_FLAGS(0));
        let alt_up = key_input(VK_MENU, 0, KEYEVENTF_KEYUP);
        SendInput(&[alt_down, alt_up], size_of::<INPUT>() as i32);
        let _ = SetForegroundWindow(hwnd);
        owns_foreground(hwnd)
    }
}

/// The visible part of a window (without its invisible resize borders).
pub fn visible_frame(hwnd: HWND) -> Option<RECT> {
    unsafe { frame_rect(hwnd) }
}

/// The on-screen rectangle that the captured picture corresponds to.
unsafe fn frame_rect(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let mut rect = RECT::default();
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut std::ffi::c_void,
            size_of::<RECT>() as u32,
        )
        .ok()?;
        (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
    }
}

/// Moves the pointer to (x, y) inside the window and applies `flags` there.
unsafe fn move_to(hwnd: HWND, x: f64, y: f64, flags: MOUSE_EVENT_FLAGS, data: u32) {
    unsafe {
        let Some(rect) = frame_rect(hwnd) else { return };
        // Clamp so the viewer can never click outside the streamed window.
        let x = x.clamp(0.0, 1.0);
        let y = y.clamp(0.0, 1.0);
        let px = rect.left as f64 + x * (rect.right - rect.left - 1) as f64;
        let py = rect.top as f64 + y * (rect.bottom - rect.top - 1) as f64;

        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN) as f64;
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN) as f64;
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN) as f64;
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN) as f64;
        if vw <= 1.0 || vh <= 1.0 {
            return;
        }
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ((px - vx) * 65535.0 / (vw - 1.0)).round() as i32,
                    dy: ((py - vy) * 65535.0 / (vh - 1.0)).round() as i32,
                    mouseData: data,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        SendInput(&[input], size_of::<INPUT>() as i32);
    }
}

fn button_flags(button: u8, down: bool) -> (MOUSE_EVENT_FLAGS, u32) {
    match (button, down) {
        (1, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (1, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (2, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (2, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (3, true) => (MOUSEEVENTF_XDOWN, 1),
        (3, false) => (MOUSEEVENTF_XUP, 1),
        (4, true) => (MOUSEEVENTF_XDOWN, 2),
        (4, false) => (MOUSEEVENTF_XUP, 2),
        (_, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (_, false) => (MOUSEEVENTF_LEFTUP, 0),
    }
}

fn key_input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

unsafe fn send_key(scan: u16, extended: bool, up: bool) {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    unsafe {
        SendInput(&[key_input(VIRTUAL_KEY(0), scan, flags)], size_of::<INPUT>() as i32);
    }
}

/// Types `text` into the foreground window.
///
/// Characters that exist on the host's keyboard layout are sent as ordinary
/// key presses. Anything else (accents, other scripts, emoji) falls back to
/// Unicode packets, sent one at a time with a pause: apps read the "current"
/// packet character when they get round to the message, so a fast burst of
/// packets arrives as the last character repeated.
///
/// Some apps (Windows 11 Notepad is one) also read the Shift state when they
/// process a key rather than when it was pressed. So Shift is only changed
/// after a pause that lets the app catch up, and stays held across a run of
/// characters that need it.
unsafe fn send_text(text: &str) {
    const SHIFT: u16 = 0x2A;
    const ENTER: u16 = 0x1C;
    unsafe {
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let layout = GetKeyboardLayout(thread);
        let caps_lock = GetKeyState(VK_CAPITAL.0 as i32) & 1 != 0;
        let mut shift_held = false;

        // Presses or releases Shift, first letting the app catch up on the
        // keys already sent under the old Shift state.
        let set_shift = |held: &mut bool, want: bool| {
            if *held != want {
                std::thread::sleep(MODIFIER_SETTLE_PAUSE);
                send_key(SHIFT, false, !want);
                *held = want;
            }
        };

        for ch in text.chars().take(2000) {
            if ch == '\r' {
                continue;
            }
            if ch == '\n' {
                set_shift(&mut shift_held, false);
                send_key(ENTER, false, false);
                send_key(ENTER, false, true);
                std::thread::sleep(KEY_PAUSE);
                continue;
            }
            if let Some((scan, mut shift)) = layout_key(ch, layout) {
                if caps_lock && ch.is_alphabetic() {
                    shift = !shift;
                }
                set_shift(&mut shift_held, shift);
                send_key(scan, false, false);
                send_key(scan, false, true);
                std::thread::sleep(KEY_PAUSE);
            } else {
                set_shift(&mut shift_held, false);
                let mut units = [0u16; 2];
                let mut inputs = Vec::with_capacity(4);
                for unit in ch.encode_utf16(&mut units) {
                    inputs.push(key_input(VIRTUAL_KEY(0), *unit, KEYEVENTF_UNICODE));
                    inputs.push(key_input(VIRTUAL_KEY(0), *unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
                SendInput(&inputs, size_of::<INPUT>() as i32);
                std::thread::sleep(UNICODE_PACKET_PAUSE);
            }
        }
        set_shift(&mut shift_held, false);
    }
}

/// The key (scancode, needs Shift) that produces `ch` on `layout`, if there is
/// one that needs no modifier other than Shift.
unsafe fn layout_key(ch: char, layout: HKL) -> Option<(u16, bool)> {
    let unit = u16::try_from(ch as u32).ok()?;
    unsafe {
        let found = VkKeyScanExW(unit, layout);
        if found == -1 {
            return None;
        }
        let vk = (found & 0xFF) as u32;
        let modifiers = (found >> 8) & 0xFF;
        if modifiers & !1 != 0 {
            return None; // needs Ctrl or Alt (AltGr): use the Unicode path
        }
        let scan = MapVirtualKeyExW(vk, MAPVK_VK_TO_VSC, Some(layout)) as u16;
        (scan != 0).then_some((scan, modifiers & 1 != 0))
    }
}

/// Maps a browser `KeyboardEvent.code` to a PS/2 set 1 scancode and whether it
/// is an extended key. Sending scancodes keeps shortcuts independent of the
/// keyboard layouts on either end.
///
/// The Windows keys are for a whole screen only; see `app_scancode`.
fn scancode(code: &str) -> Option<(u16, bool)> {
    let plain = |s: u16| Some((s, false));
    let extended = |s: u16| Some((s, true));
    match code {
        "Escape" => plain(0x01),
        "Digit1" => plain(0x02),
        "Digit2" => plain(0x03),
        "Digit3" => plain(0x04),
        "Digit4" => plain(0x05),
        "Digit5" => plain(0x06),
        "Digit6" => plain(0x07),
        "Digit7" => plain(0x08),
        "Digit8" => plain(0x09),
        "Digit9" => plain(0x0A),
        "Digit0" => plain(0x0B),
        "Minus" => plain(0x0C),
        "Equal" => plain(0x0D),
        "Backspace" => plain(0x0E),
        "Tab" => plain(0x0F),
        "KeyQ" => plain(0x10),
        "KeyW" => plain(0x11),
        "KeyE" => plain(0x12),
        "KeyR" => plain(0x13),
        "KeyT" => plain(0x14),
        "KeyY" => plain(0x15),
        "KeyU" => plain(0x16),
        "KeyI" => plain(0x17),
        "KeyO" => plain(0x18),
        "KeyP" => plain(0x19),
        "BracketLeft" => plain(0x1A),
        "BracketRight" => plain(0x1B),
        "Enter" => plain(0x1C),
        "ControlLeft" => plain(0x1D),
        "KeyA" => plain(0x1E),
        "KeyS" => plain(0x1F),
        "KeyD" => plain(0x20),
        "KeyF" => plain(0x21),
        "KeyG" => plain(0x22),
        "KeyH" => plain(0x23),
        "KeyJ" => plain(0x24),
        "KeyK" => plain(0x25),
        "KeyL" => plain(0x26),
        "Semicolon" => plain(0x27),
        "Quote" => plain(0x28),
        "Backquote" => plain(0x29),
        "ShiftLeft" => plain(0x2A),
        "Backslash" => plain(0x2B),
        "KeyZ" => plain(0x2C),
        "KeyX" => plain(0x2D),
        "KeyC" => plain(0x2E),
        "KeyV" => plain(0x2F),
        "KeyB" => plain(0x30),
        "KeyN" => plain(0x31),
        "KeyM" => plain(0x32),
        "Comma" => plain(0x33),
        "Period" => plain(0x34),
        "Slash" => plain(0x35),
        "ShiftRight" => plain(0x36),
        "NumpadMultiply" => plain(0x37),
        "AltLeft" => plain(0x38),
        "Space" => plain(0x39),
        "CapsLock" => plain(0x3A),
        "F1" => plain(0x3B),
        "F2" => plain(0x3C),
        "F3" => plain(0x3D),
        "F4" => plain(0x3E),
        "F5" => plain(0x3F),
        "F6" => plain(0x40),
        "F7" => plain(0x41),
        "F8" => plain(0x42),
        "F9" => plain(0x43),
        "F10" => plain(0x44),
        "ScrollLock" => plain(0x46),
        "Numpad7" => plain(0x47),
        "Numpad8" => plain(0x48),
        "Numpad9" => plain(0x49),
        "NumpadSubtract" => plain(0x4A),
        "Numpad4" => plain(0x4B),
        "Numpad5" => plain(0x4C),
        "Numpad6" => plain(0x4D),
        "NumpadAdd" => plain(0x4E),
        "Numpad1" => plain(0x4F),
        "Numpad2" => plain(0x50),
        "Numpad3" => plain(0x51),
        "Numpad0" => plain(0x52),
        "NumpadDecimal" => plain(0x53),
        "IntlBackslash" => plain(0x56),
        "F11" => plain(0x57),
        "F12" => plain(0x58),
        "NumLock" => extended(0x45),
        "NumpadEnter" => extended(0x1C),
        "ControlRight" => extended(0x1D),
        "NumpadDivide" => extended(0x35),
        "AltRight" => extended(0x38),
        "Home" => extended(0x47),
        "ArrowUp" => extended(0x48),
        "PageUp" => extended(0x49),
        "ArrowLeft" => extended(0x4B),
        "ArrowRight" => extended(0x4D),
        "End" => extended(0x4F),
        "ArrowDown" => extended(0x50),
        "PageDown" => extended(0x51),
        "Insert" => extended(0x52),
        "Delete" => extended(0x53),
        "ContextMenu" => extended(0x5D),
        "PrintScreen" => extended(0x37),
        "MetaLeft" => extended(0x5B),
        "MetaRight" => extended(0x5C),
        _ => None,
    }
}

/// The scancode for a key aimed at a single streamed app. The Windows keys
/// are left out, so the viewer cannot open the host's Start menu or use Win+
/// shortcuts to leave the app it was given.
fn app_scancode(code: &str) -> Option<(u16, bool)> {
    if code.starts_with("Meta") { None } else { scancode(code) }
}
