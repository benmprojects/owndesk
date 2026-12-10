//! The app library: the apps a person could start from the Start menu
//! (classic programs and Store apps alike), and starting one.
//!
//! Both read the signed-in user's own Start menu and start apps as that user,
//! so they must run in the user's session: in the window helper under the
//! service, or in a host started by the user.

use std::sync::Mutex;

use anyhow::{Result, anyhow};
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{BITMAP, DeleteObject, GetObjectW, HGDIOBJ};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItemImageFactory, KF_FLAG_DEFAULT,
    SHGetKnownFolderItem, SIGDN, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING, SIIGBF_ICONONLY, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, w};

/// An app in the library.
#[derive(serde::Serialize, Clone)]
pub struct App {
    /// A short id for this app (from its shell name), sent back to launch it.
    pub id: String,
    pub name: String,
    /// 32×32 RGBA, base64, like window icons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

/// The shell names of the apps last listed, by id. Only these can be launched.
static KNOWN: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Things in the Start menu that are documents or links rather than apps.
fn is_app(name: &str, parsing: &str) -> bool {
    let lower = parsing.to_ascii_lowercase();
    let documents = [".url", ".txt", ".htm", ".html", ".pdf", ".chm", ".rtf", ".md", ".ini", ".log"];
    !documents.iter().any(|ext| lower.ends_with(ext))
        && !name.to_ascii_lowercase().starts_with("uninstall")
        && !lower.starts_with("http:")
        && !lower.starts_with("https:")
}

fn short_id(parsing: &str) -> String {
    crate::store::sha256(parsing.as_bytes())[..6].iter().map(|b| format!("{b:02x}")).collect()
}

/// Runs `work` on a thread with COM set up for the shell.
fn with_com<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    std::thread::spawn(move || {
        let ready = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        let out = work();
        if ready {
            unsafe { CoUninitialize() };
        }
        out
    })
    .join()
    .map_err(|_| anyhow!("the app list could not be read"))?
}

unsafe fn display_name(item: &IShellItem, kind: SIGDN) -> Option<String> {
    unsafe {
        let raw = item.GetDisplayName(kind).ok()?;
        let text = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as *const _));
        text
    }
}

/// The apps in the Start menu, sorted by name.
pub fn list() -> Result<Vec<App>> {
    let apps = with_com(|| unsafe {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        let mut found = Vec::new();
        loop {
            let mut one = [None];
            let mut fetched = 0u32;
            if items.Next(&mut one, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(item) = one[0].take() else { break };
            let (Some(name), Some(parsing)) = (display_name(&item, SIGDN_NORMALDISPLAY), display_name(&item, SIGDN_PARENTRELATIVEPARSING)) else {
                continue;
            };
            if name.trim().is_empty() || !is_app(&name, &parsing) {
                continue;
            }
            // Icons are slow to draw for hundreds of apps, and large: the
            // viewer asks `icons` for the ones on screen.
            found.push((parsing, App { id: String::new(), name, icon: None }));
        }
        Ok(found)
    })?;
    let mut known = Vec::new();
    let mut out: Vec<App> = apps
        .into_iter()
        .map(|(parsing, mut app)| {
            app.id = short_id(&parsing);
            known.push((app.id.clone(), parsing));
            app
        })
        .collect();
    out.sort_by_key(|a| a.name.to_lowercase());
    out.dedup_by(|a, b| a.id == b.id);
    *KNOWN.lock().unwrap_or_else(|e| e.into_inner()) = known;
    Ok(out)
}

/// App icons already drawn, by shell name (None: the app has none).
static ICONS: std::sync::LazyLock<Mutex<std::collections::HashMap<String, Option<String>>>> =
    std::sync::LazyLock::new(Default::default);

/// The icons of these apps (ids from the last `list`), by id. At most 100 at
/// a time; unknown ids are left out.
pub fn icons(ids: &[String]) -> Result<std::collections::HashMap<String, String>> {
    use windows::Win32::UI::Shell::SHCreateItemInKnownFolder;
    let wanted: Vec<(String, String)> = {
        let known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        ids.iter()
            .take(100)
            .filter_map(|id| known.iter().find(|(k, _)| k == id).cloned())
            .collect()
    };
    with_com(move || {
        let mut out = std::collections::HashMap::new();
        for (id, parsing) in wanted {
            let cached = ICONS.lock().unwrap_or_else(|e| e.into_inner()).get(&parsing).cloned();
            let icon = match cached {
                Some(icon) => icon,
                None => {
                    let icon = unsafe {
                        SHCreateItemInKnownFolder::<_, IShellItemImageFactory>(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, &HSTRING::from(&parsing))
                            .ok()
                            .and_then(|f| shell_icon(&f))
                    };
                    ICONS.lock().unwrap_or_else(|e| e.into_inner()).insert(parsing, icon.clone());
                    icon
                }
            };
            if let Some(icon) = icon {
                out.insert(id, icon);
            }
        }
        Ok(out)
    })
}

/// An app's icon from the shell, as 32×32 straight-alpha RGBA in base64.
unsafe fn shell_icon(factory: &IShellItemImageFactory) -> Option<String> {
    use base64::Engine;
    unsafe {
        let size = crate::appwin::ICON_SIZE as i32;
        let bitmap = factory.GetImage(SIZE { cx: size, cy: size }, SIIGBF_ICONONLY).ok()?;
        let mut info = BITMAP::default();
        let got = GetObjectW(HGDIOBJ(bitmap.0), size_of::<BITMAP>() as i32, Some(&mut info as *mut _ as *mut _));
        let mut out = None;
        if got != 0 && !info.bmBits.is_null() && info.bmBitsPixel == 32 && info.bmWidth == size && info.bmHeight.abs() == size {
            let stride = info.bmWidthBytes as usize;
            let rows = std::slice::from_raw_parts(info.bmBits as *const u8, stride * size as usize);
            out = Some(base64::engine::general_purpose::STANDARD.encode(unpremultiply(rows, stride, size as usize, info.bmHeight > 0)));
        }
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        out
    }
}

/// Shell images are BGRA with premultiplied alpha, usually bottom-up.
fn unpremultiply(rows: &[u8], stride: usize, size: usize, bottom_up: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        let row = if bottom_up { size - 1 - y } else { y };
        for x in 0..size {
            let p = &rows[row * stride + x * 4..row * stride + x * 4 + 4];
            let a = p[3] as u32;
            let un = |c: u8| if a == 0 { 0 } else { ((c as u32 * 255 + a / 2) / a).min(255) as u8 };
            out.extend_from_slice(&[un(p[2]), un(p[1]), un(p[0]), p[3]]);
        }
    }
    out
}

/// Starts the app with this id (from the last `list`). Returns its name.
pub fn launch(id: &str) -> Result<String> {
    let lookup = |id: &str| KNOWN.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, _)| k == id).map(|(_, p)| p.clone());
    let parsing = match lookup(id) {
        Some(p) => p,
        None => {
            list()?; // the list may not have been read since this host started
            lookup(id).ok_or_else(|| anyhow!("that app is no longer in the Start menu"))?
        }
    };
    let target = format!("shell:AppsFolder\\{parsing}");
    with_com(move || {
        let result = unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(target), None, None, SW_SHOWNORMAL) };
        // ShellExecute reports success as a value above 32.
        if result.0 as usize <= 32 {
            return Err(anyhow!("Windows could not start the app (code {})", result.0 as usize));
        }
        Ok(())
    })?;
    Ok(parsing.rsplit(['\\', '!']).next().unwrap_or(&parsing).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documents_and_uninstallers_are_not_apps() {
        assert!(is_app("Notepad", "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\notepad.exe"));
        assert!(is_app("Calculator", "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"));
        assert!(!is_app("Read me", "C:\\Program Files\\X\\readme.txt"));
        assert!(!is_app("Uninstall X", "C:\\Program Files\\X\\unins000.exe"));
        assert!(!is_app("Website", "https://example.com/"));
    }

    #[test]
    fn premultiplied_bottom_up_pixels_are_converted() {
        // 2×2, bottom-up: the first row in memory is the bottom row.
        let stride = 8;
        let rows = [
            0, 0, 64, 128, 0, 0, 0, 0, // bottom: half-transparent red, clear
            255, 0, 0, 255, 0, 255, 0, 255, // top: blue, green
        ];
        let out = unpremultiply(&rows, stride, 2, true);
        assert_eq!(&out[0..4], &[0, 0, 255, 255]); // top-left blue
        assert_eq!(&out[8..12], &[128, 0, 0, 128]); // bottom-left red, straight alpha
        assert_eq!(&out[12..16], &[0, 0, 0, 0]);
    }
}
