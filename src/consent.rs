//! Asks the person signed in at the PC whether to let a device connect.
//!
//! `WTSSendMessageW` shows a message box on the console session's desktop and
//! waits for the answer. It works from the LocalSystem helper (any session)
//! and from an ordinary host process (its own session), so attended sessions
//! need no extra process in the user's session.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW,
    WTSSendMessageW, WTSUserName,
};
use windows::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MESSAGEBOX_RESULT,
};
use windows::core::{PCWSTR, PWSTR};

/// How long the person has to answer before the request is refused.
pub const TIMEOUT_SECS: u32 = 30;

#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Allowed,
    Refused,
    /// Nobody answered in time (they are away, or the PC is locked).
    NoAnswer,
    /// Nobody is signed in to ask.
    NobodySignedIn,
}

impl Answer {
    pub fn explain(&self) -> &'static str {
        match self {
            Answer::Allowed => "allowed",
            Answer::Refused => "The person at the PC refused the connection.",
            Answer::NoAnswer => "Nobody at the PC answered within 30 seconds (they may be away, or the PC is locked).",
            Answer::NobodySignedIn => "Nobody is signed in at the PC to allow the connection.",
        }
    }
}

fn signed_in_user(session: u32) -> Option<String> {
    unsafe {
        let mut buffer = PWSTR::null();
        let mut bytes = 0u32;
        WTSQuerySessionInformationW(Some(WTS_CURRENT_SERVER_HANDLE), session, WTSUserName, &mut buffer, &mut bytes).ok()?;
        let name = buffer.to_string().unwrap_or_default();
        WTSFreeMemory(buffer.0 as *mut _);
        (!name.is_empty()).then_some(name)
    }
}

/// Blocks for up to `TIMEOUT_SECS` while the person decides.
pub fn ask(device: &str, control: bool) -> Answer {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == u32::MAX || signed_in_user(session).is_none() {
        return Answer::NobodySignedIn;
    }
    let what = if control { "see and control this PC" } else { "see this PC's screen" };
    let title: Vec<u16> = "OwnDesk: remote access request".encode_utf16().collect();
    let message: Vec<u16> = format!(
        "\"{device}\" wants to {what}.\n\n\
         Only allow this if you are expecting IT support right now.\n\
         You can end the session at any time with the Disconnect button at the top of the screen.\n\n\
         Allow access?\n\n(Refused automatically in {TIMEOUT_SECS} seconds.)"
    )
    .encode_utf16()
    .collect();
    let mut response = MESSAGEBOX_RESULT(0);
    let sent = unsafe {
        WTSSendMessageW(
            Some(HANDLE(WTS_CURRENT_SERVER_HANDLE.0)),
            session,
            PCWSTR(title.as_ptr()),
            (title.len() * 2) as u32,
            PCWSTR(message.as_ptr()),
            (message.len() * 2) as u32,
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_SETFOREGROUND | MB_TOPMOST,
            TIMEOUT_SECS,
            &mut response,
            true,
        )
    };
    match (sent, response) {
        (Ok(()), IDYES) => Answer::Allowed,
        (Ok(()), r) if r.0 == 32000 => Answer::NoAnswer, // IDTIMEOUT
        (Ok(()), _) => Answer::Refused,
        (Err(e), _) => {
            eprintln!("could not ask the person at the PC: {e}");
            Answer::NoAnswer
        }
    }
}
