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

pub mod bridge;
pub mod consent;
pub mod server;
pub mod session;
pub mod transfer;

#[cfg_attr(not(mobile), allow(unused_imports))]
pub use server::start_if_enabled;

/// The PC host streams app windows through a helper process; a phone has none.
pub fn proxied_owners() -> Vec<String> {
    Vec::new()
}

pub async fn end_proxied(_device: Option<&str>, _except: Option<&str>) {}
