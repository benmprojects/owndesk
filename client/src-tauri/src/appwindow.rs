//! Remote apps as windows of their own (desktop only). Each app window on a
//! host opens in its own native window, sized to the app, with the app's
//! icon and its own taskbar button, so it sits among local apps like one.

use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::{err0, fail, store};

/// Window labels allow letters, digits and `-/:_`; anything else becomes `_`.
fn label_for(host_id: &str, kind: &str, id: u64) -> String {
    let safe: String = host_id
        .chars()
        .take(16)
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let kind = if kind == "screen" { "screen" } else { "window" };
    format!("app-{safe}-{kind}-{id}")
}

/// Percent-encodes a value for a URL query.
fn encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Opens (or brings forward) the window for one app on a host. Async on
/// purpose: building a window inside a synchronous command (which runs on the
/// main thread) deadlocks on Windows.
#[tauri::command]
pub async fn open_app_window(
    app: AppHandle,
    host_id: String,
    kind: Option<String>,
    id: u64,
    title: String,
    icon: Option<String>,
) -> Result<(), String> {
    let host = store::find_host(&host_id).map_err(err0)?;
    let kind = kind.unwrap_or_else(|| "window".into());
    let label = label_for(&host.id, &kind, id);
    if let Some(existing) = app.get_webview_window(&label) {
        let _ = existing.unminimize();
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(());
    }
    let title: String = title.chars().filter(|c| !c.is_control()).take(200).collect();
    // Where this window goes in the cascade: one step for each app window
    // already open when it was asked for.
    let slot = app.webview_windows().keys().filter(|l| l.starts_with("app-")).count() % 8;
    let url = format!(
        "index.html?host={}&open={}&kind={}&title={}&slot={slot}",
        encode(&host.id),
        id,
        encode(&kind),
        encode(&title)
    );
    let window = WebviewWindowBuilder::new(&app, &label, WebviewUrl::App(url.into()))
        .title(window_title(&title, &host.name))
        .inner_size(960.0, 640.0)
        .min_inner_size(200.0, 140.0)
        .focused(true)
        .build()
        .map_err(|e| fail(0, e))?;
    if let Some(rgba) = icon.as_deref().and_then(decode_icon) {
        let _ = window.set_icon(tauri::image::Image::new_owned(rgba, ICON_SIZE, ICON_SIZE));
    }
    #[cfg(windows)]
    own_taskbar_button(&window, &label);
    Ok(())
}

fn window_title(app_title: &str, host_name: &str) -> String {
    if app_title.trim().is_empty() {
        host_name.to_string()
    } else {
        format!("{app_title} \u{2014} {host_name}")
    }
}

/// The host sends icons as 32×32 RGBA, base64.
const ICON_SIZE: u32 = 32;

fn decode_icon(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    let rgba = base64::engine::general_purpose::STANDARD.decode(text).ok()?;
    (rgba.len() == (ICON_SIZE * ICON_SIZE * 4) as usize).then_some(rgba)
}

/// Gives the window an app id of its own, so Windows shows it as a separate
/// taskbar button with its own icon instead of grouping it under owndesk.
/// Pinning it is turned off: it can't be relaunched from a pin.
#[cfg(windows)]
fn own_taskbar_button(window: &WebviewWindow, label: &str) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Storage::EnhancedStorage::{PKEY_AppUserModel_ID, PKEY_AppUserModel_PreventPinning};
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};

    let Ok(handle) = window.hwnd() else { return };
    let hwnd = HWND(handle.0 as *mut std::ffi::c_void);
    let digest = ring::digest::digest(&ring::digest::SHA256, label.as_bytes());
    let hex: String = digest.as_ref()[..8].iter().map(|b| format!("{b:02x}")).collect();
    let app_id = format!("OwnDesk.RemoteApp.{hex}");
    unsafe {
        let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) else { return };
        let _ = store.SetValue(&PKEY_AppUserModel_PreventPinning, &PROPVARIANT::from(true));
        let _ = store.SetValue(&PKEY_AppUserModel_ID, &PROPVARIANT::from(app_id.as_str()));
        let _ = store.Commit();
    }
}

/// Sizes the calling window so its content is `width` × `height` physical
/// pixels (the app's real size), shrunk to fit the screen if needed. The first
/// time, the window is also centred on its screen.
#[tauri::command]
pub fn fit_app_window(window: WebviewWindow, width: f64, height: f64, first: bool, slot: Option<u32>) -> Result<(), String> {
    if !window.label().starts_with("app-") || !(width >= 1.0 && height >= 1.0) {
        return Err(fail(400, "not an app window"));
    }
    let (mut w, mut h) = (width.round() as u32, height.round() as u32);
    // The window's frame and title bar take some room too.
    let (frame_w, frame_h) = match (window.outer_size(), window.inner_size()) {
        (Ok(outer), Ok(inner)) => (outer.width.saturating_sub(inner.width), outer.height.saturating_sub(inner.height)),
        _ => (0, 0),
    };
    let area = window.current_monitor().ok().flatten().map(|m| *m.work_area());
    if let Some(area) = area {
        let max_w = area.size.width.saturating_sub(frame_w).max(200);
        let max_h = area.size.height.saturating_sub(frame_h).max(140);
        if w > max_w || h > max_h {
            // Keep the shape; the picture is scaled down to fit.
            let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64);
            w = (w as f64 * scale) as u32;
            h = (h as f64 * scale) as u32;
        }
    }
    window.set_size(PhysicalSize::new(w, h)).map_err(|e| fail(0, e))?;
    if first {
        if let Some(area) = area {
            // Centred, then stepped down and right by the window's cascade
            // slot, so new windows don't land exactly on top of each other.
            let step = (32.0 * window.scale_factor().unwrap_or(1.0)) as i32 * slot.unwrap_or(0).min(7) as i32;
            let (outer_w, outer_h) = ((w + frame_w) as i32, (h + frame_h) as i32);
            let room_x = (area.size.width as i32 - outer_w).max(0);
            let room_y = (area.size.height as i32 - outer_h).max(0);
            let x = area.position.x + (room_x / 2 + step).min(room_x);
            let y = area.position.y + (room_y / 2 + step).min(room_y);
            let _ = window.set_position(PhysicalPosition::new(x, y));
        }
    }
    Ok(())
}

/// Shows the app's current title (it changes as documents or tabs change).
#[tauri::command]
pub fn set_app_title(window: WebviewWindow, host_id: String, title: String) -> Result<(), String> {
    if !window.label().starts_with("app-") {
        return Err(fail(400, "not an app window"));
    }
    let host = store::find_host(&host_id).map_err(err0)?;
    let title: String = title.chars().filter(|c| !c.is_control()).take(200).collect();
    window.set_title(&window_title(&title, &host.name)).map_err(|e| fail(0, e))
}

/// Closes the calling app window.
#[tauri::command]
pub fn close_app_window(window: WebviewWindow) -> Result<(), String> {
    if !window.label().starts_with("app-") {
        return Err(fail(400, "not an app window"));
    }
    window.close().map_err(|e| fail(0, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_safe_and_distinct() {
        let a = label_for("hO1rn+x/y=", "window", 42);
        assert_eq!(a, "app-hO1rn_x_y_-window-42");
        assert_ne!(label_for("abc", "screen", 1), label_for("abc", "window", 1));
        assert_eq!(label_for("abc", "weird", 1), "app-abc-window-1");
    }

    #[test]
    fn query_values_are_encoded() {
        assert_eq!(encode("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
    }

    #[test]
    fn icons_must_be_the_right_size() {
        use base64::Engine;
        let good = base64::engine::general_purpose::STANDARD.encode(vec![0u8; 32 * 32 * 4]);
        assert!(decode_icon(&good).is_some());
        let short = base64::engine::general_purpose::STANDARD.encode(vec![0u8; 10]);
        assert!(decode_icon(&short).is_none());
    }
}
