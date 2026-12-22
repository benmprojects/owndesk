//! Privacy mode: while a paired device controls the whole screen, the PC's
//! own monitors are covered in black and its keyboard and mouse are blocked,
//! so nobody nearby sees or disturbs what is being done.
//!
//! The cover is a black window over every monitor that is left out of screen
//! capture (`WDA_EXCLUDEFROMCAPTURE`), so the viewer still gets the real
//! picture. The session bar stays above it: the person at the PC can still
//! read who is connected.
//!
//! The keyboard and mouse are blocked by a low-level filter that drops what
//! comes from the PC's own devices and lets through what the viewer sends.
//! (Windows has a call for blocking input, `BlockInput`, but on the PC this
//! was built on it stopped Ctrl+Alt+Del as well, leaving no way out.)
//!
//! Anyone at the PC can end it. Windows never shows Ctrl+Alt+Del to such a
//! filter, so it always works, and it turns privacy mode off: the cover goes,
//! the keyboard and mouse work again, and the viewer is told. The cover says
//! so. The same happens when the PC locks by itself.
//!
//! What it can't cover: the mouse pointer, and the few things Windows draws
//! above every ordinary window (the Start menu, notifications, the Alt+Tab
//! switcher). A menu or tooltip can show for a moment before the cover is
//! back on top of it.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, COLORREF, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, DeleteObject, DrawTextW, EndPaint, GetStockObject, SelectObject, SetBkMode, SetTextColor,
    BLACK_BRUSH, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_NOPREFIX,
    DT_WORDBREAK, FF_DONTCARE, FW_NORMAL, HBRUSH, HGDIOBJ, OUT_DEFAULT_PRECIS, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::EnumProcesses;
use windows::Win32::System::StationsAndDesktops::{CloseDesktop, DESKTOP_ACCESS_FLAGS, OpenInputDesktop};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, GetMessageW,
    GetSystemMetrics, HC_ACTION, HWND_TOPMOST, KBDLLHOOKSTRUCT, KillTimer, LLKHF_INJECTED, LLMHF_INJECTED, LWA_ALPHA, MSG,
    MSLLHOOKSTRUCT, PostThreadMessageW, RegisterClassW, SetWindowsHookExW, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL,
    SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos, TranslateMessage,
    WDA_EXCLUDEFROMCAPTURE, WM_PAINT, WM_QUIT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PWSTR, w};

// ── the cover ───────────────────────────────────────────────────────────────

const ON_TOP_TIMER: usize = 9;
/// How often the cover puts itself back above whatever has opened since.
const ON_TOP_EVERY_MS: u32 = 100;
const NOTICE: &str = "OwnDesk: a paired device is controlling this PC with the screens blanked.\nPress Ctrl+Alt+Del to see the screen.";
const GREY: COLORREF = COLORREF(0x0054_4C46); // RGB(70, 76, 84)

thread_local! {
    static NOTICE_TEXT: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
}

/// The black cover over every monitor. Gone when dropped.
pub struct Cover {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Cover {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Covers every monitor. Must be called in the signed-in user's session (see
/// `crate::show_privacy_cover`). None if the window could not be made.
pub fn cover() -> Option<Cover> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let thread = std::thread::Builder::new().name("privacy-cover".into()).spawn(move || run_cover(ready_tx)).ok()?;
    match ready_rx.recv() {
        Ok(Some(thread_id)) => Some(Cover { thread_id, thread: Some(thread) }),
        _ => {
            let _ = thread.join();
            None
        }
    }
}

/// The whole desktop, across every monitor: left, top, width, height.
unsafe fn all_screens() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

fn run_cover(ready: mpsc::Sender<Option<u32>>) {
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            let _ = ready.send(None);
            return;
        };
        let class = WNDCLASSW {
            lpfnWndProc: Some(cover_proc),
            hInstance: module.into(),
            lpszClassName: w!("owndesk-privacy-cover"),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        };
        RegisterClassW(&class); // fails harmlessly if already registered
        NOTICE_TEXT.with(|t| *t.borrow_mut() = NOTICE.encode_utf16().collect());

        let (x, y, width, height) = all_screens();
        // Clicks pass straight through: the viewer's mouse still reaches the
        // apps underneath, and the cover never takes the keyboard.
        let made = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            w!("owndesk-privacy-cover"),
            w!("OwnDesk privacy mode"),
            WS_POPUP,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(module.into()),
            None,
        );
        let Ok(window) = made else {
            let _ = ready.send(None);
            return;
        };
        let _ = SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA);
        // Left out of capture before it is ever shown: were that refused, a
        // visible cover would blank the viewer's picture too.
        if SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE).is_err() {
            let _ = DestroyWindow(window);
            let _ = ready.send(None);
            return;
        }
        on_top(window);
        SetTimer(Some(window), ON_TOP_TIMER, ON_TOP_EVERY_MS, None);
        let _ = ready.send(Some(GetCurrentThreadId()));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = KillTimer(Some(window), ON_TOP_TIMER);
        let _ = DestroyWindow(window);
    }
}

/// Puts the cover over everything again, sized to the monitors as they are
/// now, and the session bar back above the cover.
unsafe fn on_top(cover: HWND) {
    unsafe {
        let (x, y, width, height) = all_screens();
        let _ = SetWindowPos(cover, Some(HWND_TOPMOST), x, y, width, height, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        // The bar is several windows. They are all found first and only then
        // lifted: "the next one" follows the order on screen, so lifting each
        // as it is found puts it back in front of the search, which then never
        // ends. Lifted from the back, they keep their order. Not waiting for
        // the bar's own thread (ASYNC) means it can't hold this one up.
        for window in session_bar_windows().into_iter().rev() {
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
            let _ = SetWindowPos(window, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
        }
    }
}

/// The session bar's windows, front to back. Ends even if the order on screen
/// changes meanwhile: it stops at a window it has already seen.
unsafe fn session_bar_windows() -> Vec<HWND> {
    let mut found: Vec<HWND> = Vec::new();
    while let Ok(next) = unsafe { FindWindowExW(None, found.last().copied(), w!("owndesk-session-bar"), None) } {
        if next.is_invalid() || found.contains(&next) {
            break;
        }
        found.push(next);
    }
    found
}

unsafe extern "system" fn cover_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_TIMER if wparam.0 == ON_TOP_TIMER => {
                on_top(hwnd);
                LRESULT(0)
            }
            WM_PAINT => {
                // The notice, low on the main screen.
                let mut paint = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut paint);
                let scale = |px: i32| px * GetDpiForSystem() as i32 / 96;
                let font = CreateFontW(
                    -scale(15), 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32, w!("Segoe UI"),
                );
                let before = SelectObject(hdc, HGDIOBJ(font.0));
                SetTextColor(hdc, GREY);
                SetBkMode(hdc, TRANSPARENT);
                // The main screen starts at (0, 0) of the desktop; the cover
                // starts at the desktop's own top-left corner.
                let (left, top, ..) = all_screens();
                let (main_w, main_h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
                let mut area = RECT { left: -left, top: -top + main_h - scale(150), right: -left + main_w, bottom: -top + main_h - scale(60) };
                NOTICE_TEXT.with(|t| {
                    DrawTextW(hdc, &mut t.borrow_mut(), &mut area, DT_CENTER | DT_WORDBREAK | DT_NOPREFIX);
                });
                SelectObject(hdc, before);
                let _ = DeleteObject(HGDIOBJ(font.0));
                let _ = EndPaint(hwnd, &paint);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// ── the PC's own keyboard and mouse ─────────────────────────────────────────

/// Blocks the PC's own keyboard and mouse while it lives. What the viewer
/// sends is injected input, which is let through. Ctrl+Alt+Del never reaches
/// a filter like this, so the person at the PC always has it.
///
/// If this program ends, or the filter ever stops answering, Windows takes
/// the filter away and the keyboard and mouse work again.
struct Blocker {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Blocker {
    fn start() -> Option<Blocker> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new().name("privacy-input".into()).spawn(move || run_blocker(ready_tx)).ok()?;
        match ready_rx.recv() {
            Ok(Some(thread_id)) => Some(Blocker { thread_id, thread: Some(thread) }),
            _ => {
                let _ = thread.join();
                None
            }
        }
    }
}

impl Drop for Blocker {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_blocker(ready: mpsc::Sender<Option<u32>>) {
    unsafe {
        let module = GetModuleHandleW(None).ok().map(|m| m.into());
        let Ok(keys) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(drop_own_keys), module, 0) else {
            let _ = ready.send(None);
            return;
        };
        let Ok(mouse) = SetWindowsHookExW(WH_MOUSE_LL, Some(drop_own_mouse), module, 0) else {
            let _ = UnhookWindowsHookEx(keys);
            let _ = ready.send(None);
            return;
        };
        let _ = ready.send(Some(GetCurrentThreadId()));
        // The filters are called on this thread, through its message queue.
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = UnhookWindowsHookEx(keys);
        let _ = UnhookWindowsHookEx(mouse);
    }
}

unsafe extern "system" fn drop_own_keys(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 {
            let event = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            if !event.flags.contains(LLKHF_INJECTED) {
                return LRESULT(1); // from the PC's own keyboard: dropped
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

unsafe extern "system" fn drop_own_mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 {
            let event = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            if event.flags & LLMHF_INJECTED == 0 {
                return LRESULT(1); // from the PC's own mouse: dropped
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

// ── one session's privacy mode ──────────────────────────────────────────────

/// How long after the viewer's own Ctrl+Alt+Del or lock a switch away from
/// the desktop is put down to the viewer, not to someone at the PC.
const VIEWER_DID_IT: Duration = Duration::from_secs(3);

/// A line for the helper's log (`%ProgramData%\owndesk\helper.log`).
fn debug(line: &str) {
    crate::desktop::hlog(&format!("privacy: {line}"));
}

struct Shared {
    on: AtomicBool,
    ended: AtomicBool,
    /// The cover, while it is asked for.
    cover: Mutex<Option<Box<dyn Send>>>,
    /// The block on the PC's own keyboard and mouse, while it is on.
    blocker: Mutex<Option<Blocker>>,
    /// When the viewer last asked for something that leaves the desktop.
    viewer_left: Mutex<Option<Instant>>,
    /// Lines for the viewer ({"t":"privacy",…}).
    notes: tokio::sync::mpsc::UnboundedSender<String>,
    runtime: tokio::runtime::Handle,
    who: String,
}

/// Privacy mode for one whole-screen session. Off when dropped or ended.
pub struct Privacy(Arc<Shared>);

impl Privacy {
    /// `notes` reaches the viewer.
    pub fn new(
        notes: tokio::sync::mpsc::UnboundedSender<String>,
        runtime: tokio::runtime::Handle,
        who: String,
    ) -> Privacy {
        let shared = Arc::new(Shared {
            on: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            cover: Mutex::new(None),
            blocker: Mutex::new(None),
            viewer_left: Mutex::new(None),
            notes,
            runtime,
            who,
        });
        let watched = Arc::clone(&shared);
        let _ = std::thread::Builder::new().name("privacy-watch".into()).spawn(move || watch(watched));
        Privacy(shared)
    }

    /// The viewer turns privacy mode on or off.
    pub fn set(&self, on: bool) {
        if self.0.ended.load(Ordering::SeqCst) {
            return;
        }
        if on {
            self.0.turn_on();
        } else {
            self.0.turn_off(None);
        }
    }

    /// The viewer is about to leave the desktop itself (its Ctrl+Alt+Del, or
    /// locking the PC): the next switch is not someone at the PC.
    pub fn viewer_leaving(&self) {
        *self.0.viewer_left.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    /// The session is over: nothing of privacy mode stays behind.
    pub fn end(&self) {
        self.0.ended.store(true, Ordering::SeqCst);
        self.0.turn_off(None);
    }
}

impl Drop for Privacy {
    fn drop(&mut self) {
        self.end();
    }
}

impl Shared {
    fn block(&self, on: bool) {
        let mut blocker = self.blocker.lock().unwrap_or_else(|e| e.into_inner());
        if !on {
            let old = blocker.take();
            drop(blocker);
            drop(old); // stops the filter, outside the lock
        } else if blocker.is_none() {
            *blocker = Blocker::start();
            debug(&format!("the PC's keyboard and mouse blocked: {}", blocker.is_some()));
        }
    }

    fn tell(&self, on: bool, why: Option<&str>) {
        let _ = self.notes.send(serde_json::json!({ "t": "privacy", "on": on, "why": why }).to_string());
    }

    fn turn_on(&self) {
        let was = self.on.swap(true, Ordering::SeqCst);
        {
            let mut cover = self.cover.lock().unwrap_or_else(|e| e.into_inner());
            if cover.is_none() {
                *cover = crate::show_privacy_cover(&self.runtime);
            }
        }
        // The filter belongs to the ordinary desktop: at the sign-in,
        // Ctrl+Alt+Del and administrator-prompt screens the PC's own
        // keyboard and mouse work as ever.
        self.block(true);
        if !was {
            crate::audit::record(crate::audit::Event::Changed, &format!("privacy mode on for \"{}\"", self.who));
        }
        self.tell(true, None);
    }

    fn turn_off(&self, why: Option<&str>) {
        let was = self.on.swap(false, Ordering::SeqCst);
        let cover = self.cover.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(cover);
        self.block(false);
        if was {
            crate::audit::record(
                crate::audit::Event::Changed,
                &format!("privacy mode off for \"{}\"{}", self.who, if why.is_some() { " (ended at the PC)" } else { "" }),
            );
            self.tell(false, why);
        }
    }
}

/// Follows the desktop while the session lasts. Leaving the ordinary desktop
/// (Ctrl+Alt+Del, the lock screen) ends privacy mode, unless the viewer did
/// that itself a moment ago or it is an administrator prompt.
fn watch(shared: Arc<Shared>) {
    let mut was_there = on_the_desktop();
    debug(&format!("watcher started, on the desktop: {was_there}"));
    while !shared.ended.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(150));
        let there = on_the_desktop();
        if there == was_there {
            continue;
        }
        was_there = there;
        debug(&format!("desktop changed: on the desktop {there}, privacy on {}", shared.on.load(Ordering::SeqCst)));
        if !shared.on.load(Ordering::SeqCst) {
            continue;
        }
        if there {
            continue;
        }
        let viewer = shared
            .viewer_left
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .is_some_and(|at| at.elapsed() <= VIEWER_DID_IT);
        let prompt = admin_prompt_showing();
        debug(&format!("left the desktop: viewer's doing {viewer}, administrator prompt {prompt}"));
        if !viewer && !prompt {
            shared.turn_off(Some("Privacy mode was turned off at the PC: someone pressed Ctrl+Alt+Del, or the PC locked."));
        }
    }
    debug("watcher ended");
}

/// True when the ordinary desktop is the one on screen (not the sign-in,
/// Ctrl+Alt+Del or administrator-prompt screen).
pub(crate) fn on_the_desktop() -> bool {
    unsafe {
        match OpenInputDesktop(Default::default(), false, DESKTOP_ACCESS_FLAGS(0x0001)) {
            Ok(desktop) => {
                let name = crate::input::desktop_name(HANDLE(desktop.0));
                let _ = CloseDesktop(desktop);
                name.eq_ignore_ascii_case("Default")
            }
            // A program that isn't LocalSystem can't open the secure desktop.
            Err(_) => false,
        }
    }
}

/// True when Windows is showing an administrator (UAC) prompt, which has the
/// secure desktop to itself. The viewer's own work brings these up.
fn admin_prompt_showing() -> bool {
    unsafe {
        let mut ids = vec![0u32; 4096];
        let mut bytes = 0u32;
        if EnumProcesses(ids.as_mut_ptr(), (ids.len() * 4) as u32, &mut bytes).is_err() {
            return false;
        }
        ids.truncate(bytes as usize / 4);
        ids.into_iter().filter(|id| *id != 0).any(|id| {
            let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id) else { return false };
            let mut path = [0u16; 512];
            let mut length = path.len() as u32;
            let named = QueryFullProcessImageNameW(process, PROCESS_NAME_FORMAT(0), PWSTR(path.as_mut_ptr()), &mut length).is_ok();
            let _ = CloseHandle(process);
            named && String::from_utf16_lossy(&path[..length as usize]).to_ascii_lowercase().ends_with("\\consent.exe")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Covers the real screens for two seconds:
    /// `cargo test --release -- --ignored the_cover_shows`
    #[test]
    #[ignore]
    fn the_cover_shows_and_goes() {
        let cover = cover().expect("the cover was made");
        std::thread::sleep(Duration::from_secs(2));
        let found = unsafe { FindWindowExW(None, None, w!("owndesk-privacy-cover"), None) };
        assert!(found.is_ok_and(|window| !window.is_invalid()), "the cover is on screen");
        drop(cover);
        let after = unsafe { FindWindowExW(None, None, w!("owndesk-privacy-cover"), None) };
        assert!(!after.is_ok_and(|window| !window.is_invalid()), "the cover is gone");
    }

    /// The session bar is several windows, and the cover lifts them all above
    /// itself: that must come to an end. (It once went round them forever, and
    /// the window helper stopped answering.) Covers the real screens for a
    /// second: `cargo test --release -- --ignored the_cover_shows`
    #[test]
    #[ignore]
    fn the_cover_shows_over_the_session_bar() {
        let bar = crate::indicator::show("Test device", true, Box::new(|| {})).expect("the bar shows");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let cover = cover();
            let _ = tx.send(cover.is_some());
            std::thread::sleep(Duration::from_secs(1)); // several turns of its timer
            drop(cover);
            let _ = tx.send(true);
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true), "the cover came up over the bar");
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true), "the cover went away again");
        drop(bar);
    }
}
