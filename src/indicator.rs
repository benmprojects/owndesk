//! The session bar: while a device is connected, the person at the PC sees a
//! red border round the main screen and a bar at the top saying who is
//! connected, with a Disconnect button.
//!
//! Both are excluded from screen capture (`WDA_EXCLUDEFROMCAPTURE`), so they
//! never appear in the stream or get in the remote person's way.
//!
//! The windows must belong to the signed-in user's session. A host running as
//! that user shows them itself; under the service, the LocalSystem helper asks
//! the window helper (which runs as the user) to show them. See `main.rs`.

use std::cell::RefCell;
use std::sync::mpsc;
use std::thread::JoinHandle;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, DeleteObject, HBRUSH, HDC, HFONT, HGDIOBJ, SetBkMode, SetTextColor, TRANSPARENT,
    CLEARTYPE_QUALITY, FW_SEMIBOLD, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, DEFAULT_PITCH, FF_DONTCARE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    BS_PUSHBUTTON, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetSystemMetrics,
    HMENU, HWND_TOPMOST, KillTimer, LWA_ALPHA, MSG, PostQuitMessage, PostThreadMessageW, RegisterClassW,
    SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SendMessageW, SetLayeredWindowAttributes,
    SetTimer, SetWindowDisplayAffinity, SetWindowPos, TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_COMMAND, WM_CTLCOLORSTATIC, WM_QUIT, WM_SETFONT, WM_TIMER, WNDCLASSW, WS_CHILD, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

const RED: COLORREF = COLORREF(0x001C2BC4); // RGB(196, 43, 28) as 0x00BBGGRR
const WHITE: COLORREF = COLORREF(0x00FFFFFF);
const DISCONNECT_ID: usize = 1;
const TOPMOST_TIMER: usize = 7;
/// Static control style: centre the text vertically.
const SS_CENTERIMAGE: u32 = 0x200;

thread_local! {
    static ON_DISCONNECT: RefCell<Option<Box<dyn FnOnce() + Send>>> = const { RefCell::new(None) };
    static BRUSH: RefCell<HBRUSH> = RefCell::new(HBRUSH::default());
    static WINDOWS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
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
    let label = format!(
        "  \u{25CF}  {} is {} this PC",
        device,
        if control { "controlling" } else { "viewing" }
    );
    let (ready_tx, ready_rx) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("session-bar".into())
        .spawn(move || run(label, on_disconnect, ready_tx))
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
    text.encode_utf16().chain([0]).collect()
}

fn run(label: String, on_disconnect: Box<dyn FnOnce() + Send>, ready: mpsc::Sender<Option<u32>>) {
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            let _ = ready.send(None);
            return;
        };
        let brush = CreateSolidBrush(RED);
        BRUSH.with(|b| *b.borrow_mut() = brush);
        ON_DISCONNECT.with(|slot| *slot.borrow_mut() = Some(on_disconnect));

        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            lpszClassName: w!("owndesk-session-bar"),
            hbrBackground: brush,
            ..Default::default()
        };
        RegisterClassW(&class); // fails harmlessly if already registered

        let scale = |px: i32| px * GetDpiForSystem() as i32 / 96;
        let (screen_w, screen_h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let (bar_w, bar_h) = (scale(460), scale(34));
        let make = |ex: WINDOW_EX_STYLE, style: WINDOW_STYLE, class: PCWSTR, text: PCWSTR, x, y, w, h, parent: Option<HWND>, id: usize| {
            CreateWindowExW(ex, class, text, style, x, y, w, h, parent, Some(HMENU(id as *mut _)), Some(module.into()), None)
        };

        let bar = make(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            WS_POPUP | WS_VISIBLE,
            w!("owndesk-session-bar"),
            w!("OwnDesk session"),
            (screen_w - bar_w) / 2,
            0,
            bar_w,
            bar_h,
            None,
            0,
        );
        let Ok(bar) = bar else {
            let _ = ready.send(None);
            return;
        };
        let font = CreateFontW(
            -scale(14), 0, 0, 0, FW_SEMIBOLD.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY, (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32, w!("Segoe UI"),
        );
        let text = wide(&label);
        let button_w = scale(100);
        let children = [
            make(
                WINDOW_EX_STYLE(0),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(SS_CENTERIMAGE),
                w!("STATIC"),
                PCWSTR(text.as_ptr()),
                0,
                0,
                bar_w - button_w - scale(10),
                bar_h,
                Some(bar),
                0,
            ),
            make(
                WINDOW_EX_STYLE(0),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                w!("BUTTON"),
                w!("Disconnect"),
                bar_w - button_w - scale(5),
                scale(4),
                button_w,
                bar_h - scale(8),
                Some(bar),
                DISCONNECT_ID,
            ),
        ];
        for child in children.iter().flatten() {
            SendMessageW(*child, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        }

        // A thin red frame round the main screen. Clicks pass straight through.
        let edge = scale(4);
        let mut all = vec![bar];
        for (x, y, w, h) in [
            (0, 0, screen_w, edge),
            (0, screen_h - edge, screen_w, edge),
            (0, 0, edge, screen_h),
            (screen_w - edge, 0, edge, screen_h),
        ] {
            if let Ok(frame) = make(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
                WS_POPUP | WS_VISIBLE,
                w!("owndesk-session-bar"),
                w!(""),
                x,
                y,
                w,
                h,
                None,
                0,
            ) {
                let _ = SetLayeredWindowAttributes(frame, COLORREF(0), 210, LWA_ALPHA);
                all.push(frame);
            }
        }
        for window in &all {
            let _ = SetWindowDisplayAffinity(*window, WDA_EXCLUDEFROMCAPTURE);
        }
        WINDOWS.with(|w| *w.borrow_mut() = all.clone());
        // Full-screen apps can push topmost windows down; push back every 2 s.
        SetTimer(Some(bar), TOPMOST_TIMER, 2000, None);

        let _ = ready.send(Some(GetCurrentThreadId()));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(Some(bar), TOPMOST_TIMER);
        for window in all {
            let _ = DestroyWindow(window);
        }
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _: HFONT = font;
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND if wparam.0 & 0xFFFF == DISCONNECT_ID => {
                if let Some(callback) = ON_DISCONNECT.with(|slot| slot.borrow_mut().take()) {
                    callback();
                }
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_CTLCOLORSTATIC => {
                let hdc = HDC(wparam.0 as *mut _);
                SetTextColor(hdc, WHITE);
                SetBkMode(hdc, TRANSPARENT);
                LRESULT(BRUSH.with(|b| b.borrow().0 as isize))
            }
            WM_TIMER if wparam.0 == TOPMOST_TIMER => {
                for window in WINDOWS.with(|w| w.borrow().clone()) {
                    let _ = SetWindowPos(window, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
