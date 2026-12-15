//! The session bar: while a device is connected, the person at the PC sees a
//! red border round the main screen and a bar at the top saying who is
//! connected and for how long, with a Disconnect button.
//!
//! Both are excluded from screen capture (`WDA_EXCLUDEFROMCAPTURE`), so they
//! never appear in the stream or get in the remote person's way.
//!
//! The bar is drawn by hand (GDI, double-buffered) rather than from standard
//! controls, so it can look like the rest of OwnDesk: a dark rounded bar, a
//! blinking red dot, and a flat red button.
//!
//! The windows must belong to the signed-in user's session. A host running as
//! that user shows them itself; under the service, the LocalSystem helper asks
//! the window helper (which runs as the user) to show them. See `main.rs`.

use std::cell::RefCell;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Instant;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    CreateRoundRectRgn, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE,
    DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, FillRect,
    GetStockObject, GetTextExtentPoint32W, HBRUSH, HDC, HFONT, HGDIOBJ, InvalidateRect, NULL_PEN, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, RoundRect, SRCCOPY, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetSystemMetrics, HWND_TOPMOST,
    IDC_ARROW, IDC_HAND, KillTimer, LWA_ALPHA, LoadCursorW, MA_NOACTIVATE, MSG, PostQuitMessage, PostThreadMessageW,
    RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetCursor,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos, TranslateMessage,
    WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_PAINT, WM_QUIT, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};
use windows::core::w;

/// Colours as 0x00BBGGRR.
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((b as u32) << 16 | (g as u32) << 8 | r as u32)
}
const FRAME: COLORREF = rgb(196, 43, 28);
const BAR: COLORREF = rgb(27, 31, 38);
const TEXT: COLORREF = rgb(240, 243, 246);
const DIM: COLORREF = rgb(154, 166, 179);
const DOT_ON: COLORREF = rgb(255, 77, 77);
const DOT_OFF: COLORREF = rgb(110, 40, 40);
const BUTTON: COLORREF = rgb(196, 43, 28);
const BUTTON_HOVER: COLORREF = rgb(216, 64, 47);
const BUTTON_DOWN: COLORREF = rgb(160, 34, 23);

/// Sent after `TrackMouseEvent` when the pointer leaves the bar.
const WM_MOUSELEAVE: u32 = 0x02A3;

/// Once a second: the clock, the blinking dot, and staying on top.
const TICK_TIMER: usize = 7;

/// Where everything sits on the bar, in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    width: i32,
    height: i32,
    dot: RECT,
    name_x: i32,
    rest_x: i32,
    clock_x: i32,
    button: RECT,
}

/// Lays the bar out from the measured widths of its pieces, at `scale` (pixels
/// for 96 dpi = 1.0). Pure, so it can be tested.
fn layout(name_w: i32, rest_w: i32, clock_w: i32, button_text_w: i32, scale: f32) -> Layout {
    let s = |px: f32| (px * scale).round() as i32;
    let height = s(40.0);
    let pad = s(14.0);
    let dot_size = s(10.0);
    let dot = RECT { left: pad, top: (height - dot_size) / 2, right: pad + dot_size, bottom: (height - dot_size) / 2 + dot_size };
    let name_x = dot.right + s(10.0);
    let rest_x = name_x + name_w + s(5.0);
    let clock_x = rest_x + rest_w + s(12.0);
    let button_h = s(28.0);
    let button_w = button_text_w + s(28.0);
    let button_left = clock_x + clock_w + s(14.0);
    let button_top = (height - button_h) / 2;
    let button = RECT { left: button_left, top: button_top, right: button_left + button_w, bottom: button_top + button_h };
    // The right margin matches the button's top margin, so it sits evenly.
    Layout { width: button.right + button_top, height, dot, name_x, rest_x, clock_x, button }
}

/// "4:07", or "1:02:09" after an hour.
fn clock(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

struct State {
    name: Vec<u16>,
    rest: Vec<u16>,
    button_text: Vec<u16>,
    bold: HFONT,
    regular: HFONT,
    layout: Layout,
    radius: i32,
    started: Instant,
    dot_on: bool,
    hover: bool,
    pressed: bool,
    tracking: bool,
    on_disconnect: Option<Box<dyn FnOnce() + Send>>,
    windows: Vec<HWND>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Hides the bar and border when dropped.
pub struct Indicator {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Indicator {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Shows the bar for `device`. `on_disconnect` runs (once) if the person
/// clicks Disconnect. Returns None if the windows could not be created.
pub fn show(device: &str, control: bool, on_disconnect: Box<dyn FnOnce() + Send>) -> Option<Indicator> {
    show_with(device, control, on_disconnect, true)
}

fn show_with(device: &str, control: bool, on_disconnect: Box<dyn FnOnce() + Send>, hide_from_capture: bool) -> Option<Indicator> {
    let name = device.to_string();
    let rest = format!("is {} this PC", if control { "controlling" } else { "viewing" });
    let (ready_tx, ready_rx) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("session-bar".into())
        .spawn(move || run(name, rest, on_disconnect, hide_from_capture, ready_tx))
        .ok()?;
    match ready_rx.recv() {
        Ok(Some(thread_id)) => Some(Indicator { thread_id, thread: Some(thread) }),
        _ => {
            let _ = thread.join();
            None
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn font(size: i32, weight: u32) -> HFONT {
    unsafe {
        CreateFontW(
            -size, 0, 0, 0, weight as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY, (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32, w!("Segoe UI"),
        )
    }
}

fn measure(dc: HDC, font: HFONT, text: &[u16]) -> i32 {
    unsafe {
        let old = SelectObject(dc, HGDIOBJ(font.0));
        let mut size = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, text, &mut size);
        SelectObject(dc, old);
        size.cx
    }
}

fn run(name: String, rest: String, on_disconnect: Box<dyn FnOnce() + Send>, hide_from_capture: bool, ready: mpsc::Sender<Option<u32>>) {
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            let _ = ready.send(None);
            return;
        };
        let frame_brush = CreateSolidBrush(FRAME);
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            lpszClassName: w!("owndesk-session-bar"),
            hbrBackground: frame_brush,
            ..Default::default()
        };
        RegisterClassW(&class); // fails harmlessly if already registered

        let scale = GetDpiForSystem() as f32 / 96.0;
        let px = |v: f32| (v * scale).round() as i32;
        let (screen_w, screen_h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));

        // Measure the pieces on a scratch DC, then size the bar to fit them.
        let bold = font(px(14.0), FW_SEMIBOLD.0);
        let regular = font(px(14.0), FW_NORMAL.0);
        let (name_w, rest_w, clock_w, button_w) = {
            let dc = CreateCompatibleDC(None);
            let sizes = (
                measure(dc, bold, &wide(&name)),
                measure(dc, regular, &wide(&rest)),
                measure(dc, regular, &wide("0:00:00")),
                measure(dc, bold, &wide("Disconnect")),
            );
            let _ = DeleteDC(dc);
            sizes
        };
        // A very long device name is cut, not allowed to push the bar off the screen.
        let name_w = name_w.min(px(320.0));
        let layout = layout(name_w, rest_w, clock_w, button_w, scale);

        let make = |ex: WINDOW_EX_STYLE, x, y, w, h| {
            CreateWindowExW(ex, w!("owndesk-session-bar"), w!("OwnDesk session"), WS_POPUP | WS_VISIBLE, x, y, w, h, None, None, Some(module.into()), None)
        };
        let Ok(bar) = make(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            (screen_w - layout.width) / 2,
            px(8.0),
            layout.width,
            layout.height,
        ) else {
            let _ = ready.send(None);
            return;
        };
        // Rounded corners: Windows 11 draws them smoothly; Windows 10 gets a
        // clipped shape instead.
        let preference = DWMWCP_ROUND;
        let rounded = DwmSetWindowAttribute(
            bar,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &preference as *const _ as *const _,
            std::mem::size_of_val(&preference) as u32,
        )
        .is_ok();
        if !rounded {
            let r = px(16.0);
            let region = CreateRoundRectRgn(0, 0, layout.width + 1, layout.height + 1, r, r);
            SetWindowRgn(bar, Some(region), true);
        }

        // A thin red frame round the main screen. Clicks pass straight through.
        let edge = px(4.0);
        let mut all = vec![bar];
        for (x, y, w, h) in [
            (0, 0, screen_w, edge),
            (0, screen_h - edge, screen_w, edge),
            (0, 0, edge, screen_h),
            (screen_w - edge, 0, edge, screen_h),
        ] {
            if let Ok(frame) = make(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT, x, y, w, h) {
                let _ = SetLayeredWindowAttributes(frame, COLORREF(0), 210, LWA_ALPHA);
                all.push(frame);
            }
        }
        if hide_from_capture {
            for window in &all {
                let _ = SetWindowDisplayAffinity(*window, WDA_EXCLUDEFROMCAPTURE);
            }
        }

        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                name: wide(&name),
                rest: wide(&rest),
                button_text: wide("Disconnect"),
                bold,
                regular,
                layout,
                radius: px(6.0),
                started: Instant::now(),
                dot_on: true,
                hover: false,
                pressed: false,
                tracking: false,
                on_disconnect: Some(on_disconnect),
                windows: all.clone(),
            })
        });
        let _ = InvalidateRect(Some(bar), None, false);
        // Full-screen apps can push topmost windows down; push back each tick.
        SetTimer(Some(bar), TICK_TIMER, 1000, None);

        let _ = ready.send(Some(GetCurrentThreadId()));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(Some(bar), TICK_TIMER);
        for window in all {
            let _ = DestroyWindow(window);
        }
        STATE.with(|s| s.borrow_mut().take());
        let _ = DeleteObject(HGDIOBJ(bold.0));
        let _ = DeleteObject(HGDIOBJ(regular.0));
        let _ = DeleteObject(HGDIOBJ(frame_brush.0));
    }
}

/// Draws the whole bar into `dc` (an off-screen bitmap of the bar's size).
unsafe fn paint(dc: HDC, s: &State) {
    unsafe {
        let l = &s.layout;
        let fill = |r: &RECT, colour: COLORREF| {
            let brush = CreateSolidBrush(colour);
            FillRect(dc, r, brush);
            let _ = DeleteObject(HGDIOBJ(brush.0));
        };
        let shape = |colour: COLORREF, draw: &dyn Fn(HBRUSH)| {
            let brush = CreateSolidBrush(colour);
            let old_brush = SelectObject(dc, HGDIOBJ(brush.0));
            let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
            draw(brush);
            SelectObject(dc, old_pen);
            SelectObject(dc, old_brush);
            let _ = DeleteObject(HGDIOBJ(brush.0));
        };
        fill(&RECT { left: 0, top: 0, right: l.width, bottom: l.height }, BAR);

        shape(if s.dot_on { DOT_ON } else { DOT_OFF }, &|_| {
            let _ = Ellipse(dc, l.dot.left, l.dot.top, l.dot.right + 1, l.dot.bottom + 1);
        });

        SetBkMode(dc, TRANSPARENT);
        let text = |font: HFONT, colour: COLORREF, words: &[u16], mut rect: RECT, align| {
            let old = SelectObject(dc, HGDIOBJ(font.0));
            SetTextColor(dc, colour);
            let mut buffer = words.to_vec();
            DrawTextW(dc, &mut buffer, &mut rect, align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
            SelectObject(dc, old);
        };
        let row = |left: i32, right: i32| RECT { left, top: 0, right, bottom: l.height };
        let end_ellipsis = windows::Win32::Graphics::Gdi::DT_END_ELLIPSIS;
        text(s.bold, TEXT, &s.name, row(l.name_x, l.rest_x - 1), DT_LEFT | end_ellipsis);
        text(s.regular, DIM, &s.rest, row(l.rest_x, l.clock_x), DT_LEFT);
        let elapsed = wide(&clock(s.started.elapsed().as_secs()));
        text(s.regular, DIM, &elapsed, row(l.clock_x, l.button.left), DT_LEFT);

        let colour = if s.pressed && s.hover { BUTTON_DOWN } else if s.hover { BUTTON_HOVER } else { BUTTON };
        let b = l.button;
        shape(colour, &|_| {
            let _ = RoundRect(dc, b.left, b.top, b.right + 1, b.bottom + 1, s.radius * 2, s.radius * 2);
        });
        text(s.bold, TEXT, &s.button_text, b, DT_CENTER);
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let point = || ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
        let is_bar = STATE.with(|s| s.borrow().as_ref().is_some_and(|s| s.windows.first() == Some(&hwnd)));
        match msg {
            WM_PAINT if is_bar => {
                let mut ps = PAINTSTRUCT::default();
                let screen = BeginPaint(hwnd, &mut ps);
                STATE.with(|s| {
                    if let Some(s) = s.borrow().as_ref() {
                        let (w, h) = (s.layout.width, s.layout.height);
                        let dc = CreateCompatibleDC(Some(screen));
                        let bitmap = CreateCompatibleBitmap(screen, w, h);
                        let old = SelectObject(dc, HGDIOBJ(bitmap.0));
                        paint(dc, s);
                        let _ = BitBlt(screen, 0, 0, w, h, Some(dc), 0, 0, SRCCOPY);
                        SelectObject(dc, old);
                        let _ = DeleteObject(HGDIOBJ(bitmap.0));
                        let _ = DeleteDC(dc);
                    }
                });
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            // Clicking the bar must not take the focus from whatever the person was typing in.
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_SETCURSOR if is_bar => {
                let hover = STATE.with(|s| s.borrow().as_ref().is_some_and(|s| s.hover));
                if let Ok(cursor) = LoadCursorW(None, if hover { IDC_HAND } else { IDC_ARROW }) {
                    SetCursor(Some(cursor));
                }
                LRESULT(1)
            }
            WM_MOUSEMOVE if is_bar => {
                let (x, y) = point();
                let changed = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(s) = s.as_mut() else { return false };
                    if !s.tracking {
                        let mut track = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        s.tracking = TrackMouseEvent(&mut track).is_ok();
                    }
                    let hover = inside(&s.layout.button, x, y);
                    let changed = hover != s.hover;
                    s.hover = hover;
                    changed
                });
                if changed {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE if is_bar => {
                STATE.with(|s| {
                    if let Some(s) = s.borrow_mut().as_mut() {
                        s.hover = false;
                        s.tracking = false;
                    }
                });
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_LBUTTONDOWN if is_bar => {
                let (x, y) = point();
                let on_button = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(s) = s.as_mut() else { return false };
                    s.pressed = inside(&s.layout.button, x, y);
                    s.pressed
                });
                if on_button {
                    SetCapture(hwnd);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                LRESULT(0)
            }
            WM_LBUTTONUP if is_bar => {
                let (x, y) = point();
                let _ = ReleaseCapture();
                // A press that started and ended on the button is a click.
                let callback = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let s = s.as_mut()?;
                    let clicked = s.pressed && inside(&s.layout.button, x, y);
                    s.pressed = false;
                    if clicked { s.on_disconnect.take() } else { None }
                });
                let _ = InvalidateRect(Some(hwnd), None, false);
                if let Some(callback) = callback {
                    callback();
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TICK_TIMER => {
                let windows = STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    let Some(s) = s.as_mut() else { return Vec::new() };
                    s.dot_on = !s.dot_on;
                    s.windows.clone()
                });
                for window in &windows {
                    let _ = SetWindowPos(*window, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_reads_naturally() {
        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(247), "4:07");
        assert_eq!(clock(3729), "1:02:09");
    }

    #[test]
    fn the_pieces_sit_in_order_and_the_button_fits() {
        for scale in [1.0, 1.5, 2.0] {
            let l = layout(120, 160, 50, 70, scale);
            assert!(l.dot.right < l.name_x && l.name_x < l.rest_x && l.rest_x < l.clock_x && l.clock_x < l.button.left);
            assert!(l.button.right < l.width, "the button ends inside the bar");
            assert!(l.button.top > 0 && l.button.bottom < l.height, "the button sits inside the bar's height");
            assert_eq!(l.button.top, l.height - l.button.bottom, "centred top to bottom");
            assert_eq!(l.width - l.button.right, l.button.top, "even margin to the right");
        }
        // Twice the scale, about twice the size.
        let (one, two) = (layout(100, 100, 40, 60, 1.0), layout(200, 200, 80, 120, 2.0));
        assert!((two.width - one.width * 2).abs() <= 3);
    }

    #[test]
    fn a_click_lands_on_the_button_only_inside_it() {
        let l = layout(120, 160, 50, 70, 1.0);
        assert!(inside(&l.button, l.button.left, l.button.top));
        assert!(!inside(&l.button, l.button.right, l.button.top));
        assert!(!inside(&l.button, l.name_x, l.height / 2));
    }

    /// Shows the bar on this PC's screen for a few seconds, visible to
    /// screenshots, to look at it: `cargo test --release indicator -- --ignored`.
    #[test]
    #[ignore]
    fn show_the_bar_for_a_look() {
        let bar = show_with("Alex's laptop", true, Box::new(|| {}), false).expect("the bar shows");
        std::thread::sleep(std::time::Duration::from_secs(
            std::env::var("OWNDESK_BAR_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(6),
        ));
        drop(bar);
    }
}
