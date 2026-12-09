//! What the client needs to show a remote app as a window of its own: the
//! app's icon, and resizing the app when the client's window is resized.

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, HGDIOBJ, SelectObject,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::ExtractIconExW;
use windows::Win32::UI::WindowsAndMessaging::{
    DI_NORMAL, DestroyIcon, DrawIconEx, GCLP_HICON, GCLP_HICONSM, GetClassLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, HICON, ICON_BIG, ICON_SMALL, ICON_SMALL2, IsIconic, IsWindow, IsZoomed,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, SW_RESTORE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOZORDER, SendMessageTimeoutW, SetWindowPos, ShowWindow, WM_GETICON,
};
use windows::core::PWSTR;

/// Icons are sent as this many pixels square.
pub const ICON_SIZE: usize = 32;

fn hwnd_of(id: usize) -> HWND {
    HWND(id as *mut std::ffi::c_void)
}

/// The window's icon as `ICON_SIZE`² RGBA pixels, base64 (standard alphabet),
/// or None if it has none we can read.
pub fn icon(id: usize) -> Option<String> {
    use base64::Engine;
    let pixels = unsafe { icon_pixels(hwnd_of(id)) }?;
    Some(base64::engine::general_purpose::STANDARD.encode(pixels))
}

unsafe fn icon_pixels(hwnd: HWND) -> Option<Vec<u8>> {
    unsafe {
        // The icon the window itself shows, asked with a short timeout so a
        // hung app can't stall the list.
        for kind in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
            let mut result = 0usize;
            let answered = SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(kind as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                100,
                Some(&mut result),
            );
            if answered.0 != 0 && result != 0 {
                return draw(HICON(result as *mut std::ffi::c_void));
            }
        }
        for slot in [GCLP_HICON, GCLP_HICONSM] {
            let handle = GetClassLongPtrW(hwnd, slot);
            if handle != 0 {
                return draw(HICON(handle as *mut std::ffi::c_void));
            }
        }
        // Last, the program's own icon.
        let path = process_path(hwnd)?;
        let mut large = HICON::default();
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let found = ExtractIconExW(windows::core::PCWSTR(wide.as_ptr()), 0, Some(&mut large), None, 1);
        if found == 0 || large.is_invalid() {
            return None;
        }
        let pixels = draw(large);
        let _ = DestroyIcon(large);
        pixels
    }
}

unsafe fn process_path(hwnd: HWND) -> Option<String> {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        ok.ok()?;
        Some(String::from_utf16_lossy(&buffer[..len as usize]))
    }
}

/// Draws an icon into a 32-bit bitmap and reads it back as RGBA.
unsafe fn draw(icon: HICON) -> Option<Vec<u8>> {
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: ICON_SIZE as i32,
                biHeight: -(ICON_SIZE as i32), // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return None;
        };
        let previous = SelectObject(dc, HGDIOBJ(bitmap.0));
        let drawn = DrawIconEx(dc, 0, 0, icon, ICON_SIZE as i32, ICON_SIZE as i32, 0, None, DI_NORMAL).is_ok();
        let mut out = None;
        if drawn && !bits.is_null() {
            let bgra = std::slice::from_raw_parts(bits as *const u8, ICON_SIZE * ICON_SIZE * 4);
            out = Some(to_rgba(bgra));
        }
        SelectObject(dc, previous);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(dc);
        out
    }
}

/// BGRA (as GDI draws it) to RGBA. Old-style icons have no alpha at all; those
/// are made opaque rather than invisible.
fn to_rgba(bgra: &[u8]) -> Vec<u8> {
    let has_alpha = bgra.chunks_exact(4).any(|p| p[3] != 0);
    bgra.chunks_exact(4)
        .flat_map(|p| [p[2], p[1], p[0], if has_alpha { p[3] } else { 255 }])
        .collect()
}

/// Smallest and largest size a viewer may ask for, in pixels.
const MIN_SIDE: i32 = 160;
const MAX_SIDE: i32 = 8192;

/// Resizes window `id` so the part that is streamed (its visible frame) is
/// `width` × `height` pixels, keeping its top-left corner where it is. A
/// maximised or minimised window is restored first. The app may refuse or
/// round the size; the stream simply shows whatever size it ends up.
pub fn resize(id: usize, width: f64, height: f64) {
    if !width.is_finite() || !height.is_finite() {
        return;
    }
    let width = (width.round() as i32).clamp(MIN_SIDE, MAX_SIDE);
    let height = (height.round() as i32).clamp(MIN_SIDE, MAX_SIDE);
    let hwnd = hwnd_of(id);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let mut outer = RECT::default();
        if GetWindowRect(hwnd, &mut outer).is_err() {
            return;
        }
        // The window rectangle includes invisible resize borders; the capture
        // (and so the viewer) sees only the visible frame.
        let visible = crate::input::visible_frame(hwnd).unwrap_or(outer);
        let extra_w = (outer.right - outer.left) - (visible.right - visible.left);
        let extra_h = (outer.bottom - outer.top) - (visible.bottom - visible.top);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            width + extra_w.max(0),
            height + extra_h.max(0),
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
    }
}

// ── Fit to phone ─────────────────────────────────────────────────────────────
//
// A phone shows a window best when the window has the phone's shape. "Fit to
// phone" resizes the remote window to that shape on the monitor it is already
// on, and puts it back afterwards. The original size is written to a small
// record file first, so it can be put back even if the host crashes: at the
// next start, `restore_all` reads the record. If someone at the PC moves or
// resizes the window in the meantime, it is left where they put it.

/// One window resized for a phone, and how to put it back.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct Fitted {
    hwnd: usize,
    pid: u32,
    /// The window's own rectangle before fitting (left, top, right, bottom).
    original: [i32; 4],
    was_maximised: bool,
    /// The rectangle we set, to tell whether someone has moved it since.
    set: [i32; 4],
}

static LEDGER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn ledger_path() -> std::path::PathBuf {
    crate::store::data_dir().join("mobile_viewport_restore.json")
}

fn load_ledger() -> Vec<Fitted> {
    std::fs::read(ledger_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_ledger(entries: &[Fitted]) {
    let path = ledger_path();
    if entries.is_empty() {
        let _ = std::fs::remove_file(path);
    } else if let Ok(bytes) = serde_json::to_vec_pretty(entries) {
        let _ = crate::store::write_atomic(&path, &bytes);
    }
}

fn rect_array(r: RECT) -> [i32; 4] {
    [r.left, r.top, r.right, r.bottom]
}

/// Within a few pixels: Windows may round a size it was given.
fn near(a: [i32; 4], b: [i32; 4]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| (x - y).abs() <= 3)
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

/// The work area (screen minus taskbar) of the monitor the window is on.
fn work_area(hwnd: HWND) -> Option<RECT> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(monitor, &mut info).as_bool().then_some(info.rcWork)
    }
}

/// The effective DPI of the monitor the window is on.
fn monitor_dpi(hwnd: HWND) -> Option<u32> {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let (mut x, mut y) = (0u32, 0u32);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y).ok()?;
        (x >= 96).then_some(x)
    }
}

/// Where the fitted window goes: `width` × `height` visible pixels, scaled
/// down to fit the work area if needed, kept on screen, its top-left corner
/// staying where it was when there is room. All rectangles are visible frames.
fn fitted_frame(current: RECT, area: RECT, width: i32, height: i32) -> RECT {
    let room_w = (area.right - area.left).max(1);
    let room_h = (area.bottom - area.top).max(1);
    let scale = (room_w as f64 / width as f64).min(room_h as f64 / height as f64).min(1.0);
    let w = ((width as f64 * scale) as i32).max(MIN_SIDE.min(room_w));
    let h = ((height as f64 * scale) as i32).max(MIN_SIDE.min(room_h));
    let left = current.left.clamp(area.left, (area.right - w).max(area.left));
    let top = current.top.clamp(area.top, (area.bottom - h).max(area.top));
    RECT { left, top, right: left + w, bottom: top + h }
}

/// Resizes window `id` to the phone's shape. `width` and `height` are in the
/// phone's logical pixels (already multiplied by the chosen view density);
/// they are scaled by the window's own display scaling. Returns false if the
/// window was moved by someone at the PC since an earlier fit (then it is
/// left alone for the rest of the session).
pub fn fit(id: usize, width: f64, height: f64) -> bool {
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    if !(width.is_finite() && height.is_finite() && width >= 50.0 && height >= 50.0) {
        return true;
    }
    let hwnd = hwnd_of(id);
    let _guard = LEDGER_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return true;
        }
        let mut ledger = load_ledger();
        let mut outer = RECT::default();
        if GetWindowRect(hwnd, &mut outer).is_err() {
            return true;
        }
        let earlier = ledger.iter().position(|e| e.hwnd == id);
        if let Some(at) = earlier {
            if !near(rect_array(outer), ledger[at].set) {
                // Someone at the PC moved or resized it: leave it be, and
                // don't put the old size back over theirs.
                ledger.remove(at);
                save_ledger(&ledger);
                return false;
            }
        }
        let earlier = earlier.map(|at| ledger[at].clone());
        let was_maximised = IsZoomed(hwnd).as_bool();
        if was_maximised || IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = GetWindowRect(hwnd, &mut outer);
        }
        let Some(area) = work_area(hwnd) else { return true };
        // The display's scaling (an app that isn't DPI-aware reports 96 for
        // itself, but Windows still enlarges it on a scaled display).
        let scale = monitor_dpi(hwnd).unwrap_or_else(|| GetDpiForWindow(hwnd)).max(96) as f64 / 96.0;
        let visible = crate::input::visible_frame(hwnd).unwrap_or(outer);
        let frame = fitted_frame(visible, area, (width * scale).round() as i32, (height * scale).round() as i32);
        // Back from the visible frame to the window's own rectangle.
        let target = RECT {
            left: frame.left - (visible.left - outer.left),
            top: frame.top - (visible.top - outer.top),
            right: frame.right + (outer.right - visible.right),
            bottom: frame.bottom + (outer.bottom - visible.bottom),
        };
        // Write the record before changing anything.
        ledger.retain(|e| e.hwnd != id);
        ledger.push(Fitted {
            hwnd: id,
            pid: window_pid(hwnd),
            original: earlier.as_ref().map(|e| e.original).unwrap_or(rect_array(outer)),
            was_maximised: earlier.as_ref().map(|e| e.was_maximised).unwrap_or(was_maximised),
            set: rect_array(target),
        });
        save_ledger(&ledger);
        let _ = SetWindowPos(
            hwnd,
            None,
            target.left,
            target.top,
            target.right - target.left,
            target.bottom - target.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        // Windows may adjust the size (minimum sizes); remember what it chose.
        let mut actual = RECT::default();
        if GetWindowRect(hwnd, &mut actual).is_ok() {
            if let Some(last) = ledger.last_mut() {
                last.set = rect_array(actual);
            }
            save_ledger(&ledger);
        }
        true
    }
}

/// Puts window `id` back as it was before `fit`, unless someone at the PC has
/// moved or resized it since. Does nothing for a window that was not fitted.
pub fn unfit(id: usize) {
    let _guard = LEDGER_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut ledger = load_ledger();
    let Some(at) = ledger.iter().position(|e| e.hwnd == id) else { return };
    let entry = ledger.remove(at);
    save_ledger(&ledger);
    put_back(&entry);
}

/// At start-up: puts back any windows left fitted by a host that stopped
/// without doing so (a crash, or the PC's helper being restarted).
pub fn restore_all() {
    let _guard = LEDGER_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let ledger = load_ledger();
    for entry in &ledger {
        put_back(entry);
    }
    if !ledger.is_empty() {
        save_ledger(&[]);
    }
}

fn put_back(entry: &Fitted) {
    let hwnd = hwnd_of(entry.hwnd);
    unsafe {
        // The same window (handles can be reused by another process later).
        if !IsWindow(Some(hwnd)).as_bool() || window_pid(hwnd) != entry.pid {
            return;
        }
        let mut now = RECT::default();
        if GetWindowRect(hwnd, &mut now).is_err() || !near(rect_array(now), entry.set) {
            return; // moved by someone at the PC: theirs wins
        }
        let [left, top, right, bottom] = entry.original;
        let _ = SetWindowPos(hwnd, None, left, top, right - left, bottom - top, SWP_NOZORDER | SWP_NOACTIVATE);
        if entry.was_maximised {
            let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_MAXIMIZE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_without_alpha_become_opaque() {
        let bgra = [10, 20, 30, 0, 40, 50, 60, 0];
        assert_eq!(to_rgba(&bgra), [30, 20, 10, 255, 60, 50, 40, 255]);
        let with_alpha = [10, 20, 30, 128, 40, 50, 60, 0];
        assert_eq!(to_rgba(&with_alpha), [30, 20, 10, 128, 60, 50, 40, 0]);
    }

    #[test]
    fn fitted_frames_stay_on_screen_and_keep_shape() {
        let area = RECT { left: 0, top: 0, right: 2560, bottom: 1400 };
        // Fits as asked, top-left kept.
        let f = fitted_frame(RECT { left: 100, top: 50, right: 900, bottom: 650 }, area, 500, 1000);
        assert_eq!((f.left, f.top, f.right - f.left, f.bottom - f.top), (100, 50, 500, 1000));
        // Too tall: scaled down, same shape, moved to stay on screen.
        let f = fitted_frame(RECT { left: 2400, top: 900, right: 2500, bottom: 1000 }, area, 700, 2800);
        assert_eq!(f.bottom - f.top, 1400);
        assert_eq!(f.right - f.left, 350);
        assert!(f.right <= 2560 && f.top >= 0);
    }

    #[test]
    fn nearly_equal_rectangles_match() {
        assert!(near([0, 0, 100, 100], [2, -1, 103, 100]));
        assert!(!near([0, 0, 100, 100], [0, 0, 150, 100]));
    }
}
