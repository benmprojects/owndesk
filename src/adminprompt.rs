//! Windows' administrator prompt (UAC). Windows draws it on the secure
//! desktop, which an app window's picture never shows and its input never
//! reaches, so someone viewing a single app could neither see the prompt nor
//! answer it. While one is up, sessions tell their viewers (session.rs): the
//! viewer of an app window shows the screen instead, and goes back to the app
//! once the prompt has gone.

use std::sync::OnceLock;
use std::time::Duration;

use tokio::sync::watch;
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTS_PROCESS_INFOW, WTSEnumerateProcessesW, WTSFreeMemory,
};
use windows::Win32::System::Threading::GetCurrentProcessId;

/// How often the watcher looks, while anyone is listening.
const LOOK_EVERY: Duration = Duration::from_millis(250);

/// Whether an administrator prompt is up in this program's session: `None`
/// until the watcher has looked (a screen opened to show a prompt must not be
/// told there is none before anyone has checked). The first call starts the
/// watcher, which only looks while a session is listening.
pub fn watch() -> watch::Receiver<Option<bool>> {
    static STATE: OnceLock<watch::Sender<Option<bool>>> = OnceLock::new();
    let mut started = false;
    let state = STATE.get_or_init(|| {
        started = true;
        watch::channel(None).0
    });
    let listener = state.subscribe();
    if started {
        let spawned = std::thread::Builder::new().name("owndesk-admin-prompt".into()).spawn(|| {
            let Some(state) = STATE.get() else { return };
            // Looks in a row that found the prompt, and that didn't.
            let (mut seen, mut unseen) = (0u32, 0u32);
            loop {
                if state.receiver_count() == 0 {
                    (seen, unseen) = (0, 0);
                    state.send_if_modified(|up| up.take().is_some());
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
                if showing() {
                    (seen, unseen) = (seen.saturating_add(1), 0);
                } else {
                    (seen, unseen) = (0, unseen.saturating_add(1));
                }
                // Twice in a row either way before it counts: a prompt that
                // closes itself at once (or a slow start) is not worth
                // switching the viewer's picture for.
                let now = if seen >= 2 {
                    Some(true)
                } else if unseen >= 2 {
                    Some(false)
                } else {
                    *state.borrow()
                };
                state.send_if_modified(|was| *was != now && { *was = now; true });
                std::thread::sleep(LOOK_EVERY);
            }
        });
        if let Err(e) = spawned {
            eprintln!("could not watch for administrator prompts: {e}");
        }
    }
    listener
}

/// True when Windows' consent program (which draws the administrator
/// prompt) is running in this program's session. Listed by name without
/// opening the process: an ordinary user may not open it, as it runs as
/// LocalSystem.
///
/// Listing every program costs a few tens of milliseconds, too much four
/// times a second for as long as a session lasts. The prompt is drawn on the
/// secure desktop, so while the ordinary desktop has the input (nearly
/// always) a single quick check says there is none.
pub fn showing() -> bool {
    !crate::privacy::on_the_desktop() && running_here(is_consent)
}

/// True when a program whose file name `is` picks runs in this program's
/// session.
fn running_here(is: impl Fn(&str) -> bool) -> bool {
    unsafe {
        let mut session = 0u32;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session).is_err() {
            return false;
        }
        let mut list: *mut WTS_PROCESS_INFOW = std::ptr::null_mut();
        let mut count = 0u32;
        if WTSEnumerateProcessesW(Some(WTS_CURRENT_SERVER_HANDLE), 0, 1, &mut list, &mut count).is_err() || list.is_null() {
            return false;
        }
        let found = std::slice::from_raw_parts(list, count as usize)
            .iter()
            .any(|process| process.SessionId == session && is(&process.pProcessName.to_string().unwrap_or_default()));
        WTSFreeMemory(list.cast());
        found
    }
}

fn is_consent(name: &str) -> bool {
    name.eq_ignore_ascii_case("consent.exe")
}

/// Which screen (as the viewer numbers them: 1 is the leftmost) holds the
/// app window `hwnd`: the person viewing the app was working there.
pub fn screen_of(hwnd: usize) -> usize {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW, MonitorFromWindow};
    let device = unsafe {
        let monitor = MonitorFromWindow(HWND(hwnd as *mut _), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(monitor, (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>()).as_bool() {
            let end = info.szDevice.iter().position(|c| *c == 0).unwrap_or(info.szDevice.len());
            String::from_utf16_lossy(&info.szDevice[..end])
        } else {
            String::new()
        }
    };
    let monitors = crate::desktop::monitors().unwrap_or_default();
    screen_named(&monitors, &device)
}

/// The viewer's number for the screen called `device`; the main screen if
/// none is.
fn screen_named(monitors: &[crate::desktop::Monitor], device: &str) -> usize {
    monitors
        .iter()
        .position(|m| m.name.eq_ignore_ascii_case(device))
        .or_else(|| monitors.iter().position(|m| m.primary))
        .unwrap_or(0)
        + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Monitor, Rect};

    fn monitor(name: &str, left: i32, primary: bool) -> Monitor {
        Monitor { name: name.into(), rect: Rect { left, top: 0, width: 100, height: 100 }, primary }
    }

    #[test]
    fn the_consent_program_is_known_by_name() {
        assert!(is_consent("consent.exe"));
        assert!(is_consent("Consent.EXE"));
        assert!(!is_consent("notconsent.exe"));
        assert!(!is_consent("consent.exe.bak"));
    }

    #[test]
    fn screens_are_numbered_from_one_left_to_right() {
        let monitors = [monitor(r"\\.\DISPLAY2", 0, true), monitor(r"\\.\DISPLAY1", 100, false)];
        assert_eq!(screen_named(&monitors, r"\\.\DISPLAY2"), 1);
        assert_eq!(screen_named(&monitors, r"\\.\display1"), 2);
    }

    #[test]
    fn an_unknown_screen_means_the_main_one() {
        let monitors = [monitor(r"\\.\DISPLAY3", -100, false), monitor(r"\\.\DISPLAY1", 0, true)];
        assert_eq!(screen_named(&monitors, r"\\.\DISPLAY9"), 2);
        assert_eq!(screen_named(&monitors, ""), 2);
        assert_eq!(screen_named(&[], "anything"), 1);
    }

    #[test]
    fn programs_are_found_without_opening_them() {
        let me = std::env::current_exe().unwrap();
        let me = me.file_name().unwrap().to_string_lossy().into_owned();
        assert!(running_here(|name| name.eq_ignore_ascii_case(&me)), "this test program is found");
        assert!(!running_here(|name| name == "no-such-program.exe"));
    }
}
