//! Asks the person holding the phone whether to let a device connect (for
//! devices paired without unattended access). On Android: a notification with
//! Allow and Deny buttons; the answer comes back through the Kotlin plugin.
//! On Linux: a dialog from the app, with the same two buttons.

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
            Answer::Refused if cfg!(target_os = "linux") => "The person at the computer refused the connection.",
            Answer::Refused => "The person with the phone refused the connection.",
            Answer::NoAnswer => super::named!("Nobody answered on the ", " within 30 seconds."),
            Answer::NobodySignedIn => super::named!("This ", " can't ask anyone to allow the connection."),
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
    #[cfg(target_os = "linux")]
    {
        use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
        let Some(app) = super::APP.get() else { return Answer::NobodySignedIn };
        let what = if control { "see and control" } else { "see" };
        let (answer, answered) = std::sync::mpsc::channel();
        app.dialog()
            .message(format!(
                "\"{device}\" wants to {what} this computer.\n\nAllow it only if you know who that is. With no answer in {TIMEOUT_SECS} seconds it is refused."
            ))
            .title("OwnDesk")
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom("Allow".into(), "Deny".into()))
            .show(move |allowed| {
                let _ = answer.send(allowed);
            });
        // A dialog still on the screen after the time is up decides nothing:
        // its answer has nowhere to go.
        match answered.recv_timeout(std::time::Duration::from_secs(u64::from(TIMEOUT_SECS))) {
            Ok(true) => Answer::Allowed,
            Ok(false) => Answer::Refused,
            Err(_) => Answer::NoAnswer,
        }
    }
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    {
        let _ = (device, control);
        Answer::NobodySignedIn
    }
}
