//! Asks the person holding the phone whether to let a device connect (for
//! devices paired without unattended access). On Android: a notification with
//! Allow and Deny buttons; the answer comes back through the Kotlin plugin.

/// How long the person has to answer before the request is refused.
pub const TIMEOUT_SECS: u32 = 30;

#[derive(Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Answer {
    Allowed,
    Refused,
    /// Nobody answered in time.
    NoAnswer,
    /// There is no way to ask (not on a phone).
    NobodySignedIn,
}

impl Answer {
    pub fn explain(&self) -> &'static str {
        match self {
            Answer::Allowed => "allowed",
            Answer::Refused => "The person with the phone refused the connection.",
            Answer::NoAnswer => "Nobody answered on the phone within 30 seconds.",
            Answer::NobodySignedIn => "This phone can't ask anyone to allow the connection.",
        }
    }
}

/// Blocks for up to `TIMEOUT_SECS` while the person decides.
pub fn ask(device: &str, control: bool) -> Answer {
    #[cfg(target_os = "android")]
    {
        match crate::keystore::ask_consent(device, control, TIMEOUT_SECS) {
            Ok(answer) if answer == "allow" => Answer::Allowed,
            Ok(answer) if answer == "deny" => Answer::Refused,
            _ => Answer::NoAnswer,
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (device, control);
        Answer::NobodySignedIn
    }
}
