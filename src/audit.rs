//! The audit trail: every pairing, sign-in, refusal, session, revocation and
//! wake-up sent for another PC is written to `audit.log` in the data folder
//! (one JSON line each) and to the Windows Application event log under the
//! source "owndesk".
//!
//! `install-service` registers the event source against EventCreate.exe,
//! whose message table shows the text as-is for event ids 1–1000. Without
//! that registration Windows still records the event, with a note that the
//! description could not be found.

use std::io::Write;

#[cfg(windows)]
use windows::Win32::System::EventLog::{
    DeregisterEventSource, EVENTLOG_INFORMATION_TYPE, EVENTLOG_WARNING_TYPE, REPORT_EVENT_TYPE,
    RegisterEventSourceW, ReportEventW,
};
#[cfg(windows)]
use windows::core::{PCWSTR, w};

use super::store;

#[derive(Clone, Copy, Debug)]
pub enum Event {
    Paired,
    PairingFailed,
    SignedIn,
    SignInFailed,
    LockedOut,
    ConsentGiven,
    ConsentRefused,
    SessionStarted,
    SessionEnded,
    Revoked,
    Changed,
    Refused,
    FileReceived,
    FileSent,
    /// How the video path of a session through the rendezvous server was set up.
    Link,
    /// The Tailscale HTTPS certificate could not be renewed (`tailcert.rs`).
    CertificateFailed,
    /// A wake-up packet sent for another PC, at a paired device's request.
    WakeSent,
}

impl Event {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn id(self) -> u32 {
        match self {
            Event::Paired => 100,
            Event::PairingFailed => 101,
            Event::SignedIn => 110,
            Event::SignInFailed => 111,
            Event::LockedOut => 112,
            Event::ConsentGiven => 120,
            Event::ConsentRefused => 121,
            Event::SessionStarted => 130,
            Event::SessionEnded => 131,
            Event::Revoked => 140,
            Event::Changed => 141,
            Event::Refused => 150,
            Event::FileReceived => 160,
            Event::FileSent => 161,
            Event::Link => 170,
            Event::CertificateFailed => 180,
            Event::WakeSent => 190,
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn warning(self) -> bool {
        matches!(
            self,
            Event::PairingFailed
                | Event::SignInFailed
                | Event::LockedOut
                | Event::ConsentRefused
                | Event::Refused
                | Event::CertificateFailed
        )
    }
}

/// `audit.log` is moved to `audit.log.1` (replacing the last one) when it
/// reaches this size, so there are always between one and two of these kept.
const LOG_LIMIT: u64 = 4 * 1024 * 1024;

pub fn record(event: Event, detail: &str) {
    let line = serde_json::json!({ "time": store::now_secs(), "event": format!("{event:?}"), "detail": detail });
    let path = store::data_dir().join("audit.log");
    if std::fs::metadata(&path).is_ok_and(|log| log.len() >= LOG_LIMIT) {
        let _ = std::fs::rename(&path, path.with_extension("log.1"));
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{line}");
    }
    if std::env::var_os("OWNDESK_QUIET").is_none() {
        eprintln!("[audit] {event:?}: {detail}");
    }
    #[cfg(windows)]
    event_log(event, detail);
}

#[cfg(windows)]
fn event_log(event: Event, detail: &str) {
    let kind: REPORT_EVENT_TYPE = if event.warning() { EVENTLOG_WARNING_TYPE } else { EVENTLOG_INFORMATION_TYPE };
    let text: Vec<u16> = format!("owndesk {event:?}: {detail}").encode_utf16().chain([0]).collect();
    unsafe {
        if let Ok(source) = RegisterEventSourceW(PCWSTR::null(), w!("owndesk")) {
            let strings = [PCWSTR(text.as_ptr())];
            let _ = ReportEventW(source, kind, 0, event.id(), None, 0, Some(&strings), None);
            let _ = DeregisterEventSource(source);
        }
    }
}

/// Registers the "owndesk" event source (administrator, at install time).
#[cfg(windows)]
pub fn register_source() {
    let key = r"HKLM\SYSTEM\CurrentControlSet\Services\EventLog\Application\owndesk";
    let _ = std::process::Command::new("reg")
        .args(["add", key, "/v", "EventMessageFile", "/t", "REG_EXPAND_SZ", "/d", r"%SystemRoot%\System32\EventCreate.exe", "/f"])
        .output();
    let _ = std::process::Command::new("reg")
        .args(["add", key, "/v", "TypesSupported", "/t", "REG_DWORD", "/d", "7", "/f"])
        .output();
}
