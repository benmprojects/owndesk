//! The phone as a host: other paired devices can see and control it.
//!
//! Pairing, sign-in, the host certificate and the audit log are the PC host's
//! own code (`src/store.rs`, `auth.rs`, `tls.rs`, `audit.rs`, and `discovery.rs`
//! for being found on the local network, at the top of the
//! repository), shared here by path. This module gives them what the PC gives
//! them through its crate root: the data folder and host name
//! (`store::set_platform`), the consent prompt, and the session list.
//!
//! It runs inside the app; on Android a foreground service (HostService.kt)
//! keeps the app alive in the background while the host is on, with a
//! notification that says so and a Stop button.

// The shared files carry PC-only parts the phone doesn't call.
#![allow(dead_code)]

#[path = "../../../../src/audit.rs"]
pub mod audit;
#[path = "../../../../src/auth.rs"]
pub mod auth;
#[path = "../../../../src/discovery.rs"]
pub mod discovery;
#[path = "../../../../src/rendezvous.rs"]
pub mod rendezvous;
#[path = "../../../../src/store.rs"]
pub mod store;
#[path = "../../../../src/tls.rs"]
pub mod tls;

/// The app, for the parts of this computer's host that show something
/// (Linux: the Allow or Deny dialog). Set once, when the app starts.
#[cfg(target_os = "linux")]
pub static APP: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

/// What this host is, in what it says to people: a phone, or on Linux a computer.
pub const WHAT: &str = if cfg!(target_os = "linux") { "computer" } else { "phone" };

/// A fixed message that names this host: `named!("This ", " is busy.")` is
/// "This phone is busy.", or on Linux "This computer is busy.".
macro_rules! named {
    ($before:literal, $after:literal) => {
        if cfg!(target_os = "linux") { concat!($before, "computer", $after) } else { concat!($before, "phone", $after) }
    };
}
pub(crate) use named;

pub mod bridge;
pub mod consent;
/// This computer's own side on Linux, where a phone has its Android side.
#[cfg(target_os = "linux")]
pub mod linuxside;
/// Linux: the screen and input of a Wayland desktop, through its portal.
#[cfg(target_os = "linux")]
pub mod linuxportal;
/// Linux: what this computer plays, for the viewer to hear.
#[cfg(target_os = "linux")]
pub mod linuxsound;
pub mod server;
/// The company lock: IT's settings, behind an admin PIN. The engine is shared
/// with the PC host crate and lives beside the host's `store.rs`; here it is
/// reached as `phonehost::lock`.
#[path = "../../../../src/lock.rs"]
pub mod lock;
/// Linux: a company-locked computer keeps its host running (start at sign-in,
/// minimise instead of closing).
pub mod keeprun;
pub mod session;
pub mod transfer;

#[cfg_attr(not(any(mobile, target_os = "linux")), allow(unused_imports))]
pub use server::start_if_enabled;

/// The PC host streams app windows through a helper process; a phone has none.
pub fn proxied_sessions() -> Vec<auth::Open> {
    Vec::new()
}

pub async fn refresh_proxied() {}

pub async fn end_proxied(_device: Option<&str>, _except: Option<&str>, _why: &str) {}

/// Whether this device has a session streaming now.
pub fn connected(device_id: &str) -> bool {
    session::open_sessions().iter().any(|o| o.device_id == device_id && o.connected)
}

/// Whether this device has a session streaming, for what is only allowed
/// alongside one. Waits a moment for a session on its way: a viewer can ask
/// before this end has noticed that it is connected.
pub async fn session_open(device_id: &str) -> bool {
    for _ in 0..50 {
        if connected(device_id) {
            return true;
        }
        if !session::open_sessions().iter().any(|o| o.device_id == device_id) {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    false
}

/// A phone can't be woken over the network, so it never says how. (A Linux
/// computer could be, but its host doesn't say either, yet.)
pub fn wake_addresses() -> Vec<serde_json::Value> {
    Vec::new()
}
