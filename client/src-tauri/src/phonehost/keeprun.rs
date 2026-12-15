//! Linux: a company-locked computer keeps its host running for IT.
//!
//! On Linux the host lives in the app, as the person signed in, for as long as
//! the app runs (there is no system service as on a PC). So while the computer
//! is company-locked (lock.rs):
//!
//! * the app starts when that person signs in, minimised: an XDG autostart
//!   entry, `~/.config/autostart/owndesk-company-lock.desktop`;
//! * closing its main window minimises it instead (lib.rs), so the host stays on;
//! * the autostart entry is put back within half a minute if it goes, and that
//!   is written to the log.
//!
//! The person signed in owns all of this and can still end the app or remove
//! the entry; the computer then drops offline for IT. Removing the lock removes
//! the entry. Compiled wherever the app's host is (so it is checked on every
//! platform); used on Linux.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::audit::{self, Event};

/// The autostart entry's file name.
const ENTRY: &str = "owndesk-company-lock.desktop";
/// Passed by the autostart entry: start with the window minimised.
pub const MINIMISED: &str = "--minimised";

/// `$XDG_CONFIG_HOME/autostart`, or `~/.config/autostart`.
fn autostart_dir() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|home| PathBuf::from(home).join(".config")))?;
    Some(config.join("autostart"))
}

/// What to start: the AppImage file itself when the app runs from one (the
/// running program is inside its temporary mount), otherwise this program.
fn launcher() -> Option<PathBuf> {
    std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()).map(PathBuf::from).or_else(|| std::env::current_exe().ok())
}

/// `path` as one quoted argument of a desktop entry's Exec key. The spec
/// unescapes the value as a string first (so a backslash is written as two),
/// then the quoting (`"`, `` ` ``, `$` and `\` take a backslash); `%` is
/// doubled, as it starts a field code.
fn exec_argument(path: &Path) -> String {
    let mut out = String::from("\"");
    for c in path.to_string_lossy().chars() {
        match c {
            '"' | '`' | '$' => {
                out.push_str("\\\\");
                out.push(c);
            }
            '\\' => out.push_str("\\\\\\\\"),
            '%' => out.push_str("%%"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The autostart entry that starts `program` minimised.
pub fn desktop_entry(program: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=OwnDesk\n\
         Comment=Keeps this computer's OwnDesk host running for your IT team (company lock)\n\
         Exec={} {MINIMISED}\n\
         Terminal=false\n\
         NoDisplay=true\n\
         X-GNOME-Autostart-enabled=true\n",
        exec_argument(program)
    )
}

/// Makes the autostart entry match the lock: there while locked, gone
/// otherwise. An entry missing on a locked computer was removed by someone
/// (locking writes it), so putting it back is logged; `just_locked` is for
/// the first write, right after locking.
pub fn reassert(just_locked: bool) {
    let (Some(dir), Some(program)) = (autostart_dir(), launcher()) else { return };
    let path = dir.join(ENTRY);
    if !super::lock::locked() {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        return;
    }
    let want = desktop_entry(&program);
    let have = std::fs::read_to_string(&path).ok();
    if have.as_deref() == Some(want.as_str()) {
        return;
    }
    // Missing, or out of date (the app moved): write it.
    let written = std::fs::create_dir_all(&dir).is_ok() && super::store::write_atomic(&path, want.as_bytes()).is_ok();
    if have.is_none() && !just_locked {
        audit::record(
            Event::Changed,
            if written {
                "OwnDesk's start-at-sign-in entry had been removed while this computer is company-locked; it was put back"
            } else {
                "OwnDesk's start-at-sign-in entry has been removed while this computer is company-locked, and could not be put back"
            },
        );
    }
}

/// Keeps the entry in line with the lock: now, and every half minute while
/// the app runs. Started once, when the app starts (Linux).
pub fn watch() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(|| {
            loop {
                reassert(false);
                std::thread::sleep(Duration::from_secs(30));
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_entry_starts_the_program_minimised() {
        let entry = desktop_entry(Path::new("/home/someone/Applications/OwnDesk.AppImage"));
        assert!(entry.starts_with("[Desktop Entry]\n"), "{entry}");
        assert!(entry.contains("\nExec=\"/home/someone/Applications/OwnDesk.AppImage\" --minimised\n"), "{entry}");
        assert!(entry.contains("\nType=Application\n") && entry.contains("\nX-GNOME-Autostart-enabled=true\n"), "{entry}");
    }

    #[test]
    fn awkward_paths_are_quoted_as_the_spec_asks() {
        assert_eq!(exec_argument(Path::new("/opt/Own Desk/app")), "\"/opt/Own Desk/app\"");
        assert_eq!(exec_argument(Path::new("/a/100%/b")), "\"/a/100%%/b\"");
        assert_eq!(exec_argument(Path::new("/a/$HOME/b")), "\"/a/\\\\$HOME/b\"");
        assert_eq!(exec_argument(Path::new("/a/\"x\"/b")), "\"/a/\\\\\"x\\\\\"/b\"");
    }
}
