//! The company lock: a phone set up by IT for remote support.
//!
//! Locking freezes what the phone allows: the devices that may control it
//! (each with control and unattended access, so nobody need be at the phone)
//! and the PCs the phone's own app may connect to. Others are removed. From
//! then on the host stays on, and every change (pairing, removing a device,
//! permissions, the name, turning the host off, the rendezvous server,
//! adding or forgetting a PC) needs the admin PIN, which opens the settings
//! for a few minutes. Removing the lock needs the PIN too.
//!
//! What an app can't stop without being the phone's device owner (set up
//! after a factory reset): someone with the phone turning OwnDesk's
//! Accessibility service off, or switching off its device admin and
//! uninstalling it. Those are recorded in the log when the app next runs, and
//! IT sees the phone go offline.
//!
//! Files in the host's folder: `lock.json` (the PIN's salted hash and the
//! lists) and `locked` (an empty marker the Android side reads: it hides the
//! notification's Stop button and brings the host back after a restart).

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::audit::{self, Event};
use super::store;

/// How long the settings stay open after the PIN is given.
const OPEN_FOR: Duration = Duration::from_secs(5 * 60);
/// PBKDF2 rounds for the PIN. A PIN is short, so the slowdown after wrong
/// tries (below) does most of the protecting; this keeps the stored hash
/// from being cheap to try against.
const ROUNDS: u32 = 210_000;
/// Wrong PINs allowed before each wait, and the first wait (doubling).
const FREE_TRIES: u32 = 5;
const FIRST_WAIT: Duration = Duration::from_secs(60);

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Lock {
    salt: String,
    hash: String,
    /// Devices that may control this phone.
    pub devices: Vec<String>,
    /// PCs (saved hosts, by id) this phone's app may connect to.
    pub hosts: Vec<String>,
    pub since: u64,
}

fn dir() -> PathBuf {
    crate::store::dir().join("host")
}

fn path() -> PathBuf {
    dir().join("lock.json")
}

fn marker() -> PathBuf {
    dir().join("locked")
}

pub fn load() -> Option<Lock> {
    serde_json::from_slice(&std::fs::read(path()).ok()?).ok()
}

/// Whether this phone is locked by IT.
pub fn locked() -> bool {
    path().exists()
}

struct Gate {
    open_until: Option<Instant>,
    wrong: u32,
    wait_until: Option<Instant>,
}

static GATE: Mutex<Gate> = Mutex::new(Gate { open_until: None, wrong: 0, wait_until: None });

fn gate() -> std::sync::MutexGuard<'static, Gate> {
    GATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The settings are open: not locked, or the PIN was given a moment ago.
pub fn open() -> bool {
    !locked() || gate().open_until.is_some_and(|until| Instant::now() < until)
}

pub const LOCKED: &str = "This phone is locked by your IT team. Unlock the settings with the admin PIN first (This phone > Company lock).";

/// For each command that changes something: refuses while locked and shut.
pub fn guard() -> Result<(), String> {
    if open() { Ok(()) } else { Err(LOCKED.into()) }
}

fn hash(pin: &str, salt: &[u8]) -> Vec<u8> {
    let mut out = [0u8; 32];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(ROUNDS).expect("not zero"),
        salt,
        pin.as_bytes(),
        &mut out,
    );
    out.to_vec()
}

/// What makes a PIN: 6 to 32 digits (letters too, if IT prefers).
fn check_new_pin(pin: &str) -> Result<(), String> {
    let n = pin.chars().count();
    if !(6..=32).contains(&n) || pin.chars().any(char::is_whitespace) {
        return Err("The admin PIN must be 6 to 32 characters, with no spaces.".into());
    }
    if pin.chars().all(|c| c == pin.chars().next().unwrap_or(' ')) || "0123456789012345678901234567890123".contains(pin) {
        return Err("That PIN is too easy to guess.".into());
    }
    Ok(())
}

/// Checks the PIN, with a growing wait after too many wrong ones.
fn check_pin(lock: &Lock, pin: &str) -> Result<(), String> {
    let mut gate = gate();
    if let Some(until) = gate.wait_until {
        let now = Instant::now();
        if now < until {
            return Err(format!("Too many wrong PINs. Try again in {} s.", (until - now).as_secs() + 1));
        }
    }
    let salt = store::unb64(&lock.salt).map_err(|e| e.to_string())?;
    let expected = store::unb64(&lock.hash).map_err(|e| e.to_string())?;
    if store::same(&hash(pin, &salt), &expected) {
        gate.wrong = 0;
        gate.wait_until = None;
        return Ok(());
    }
    gate.wrong += 1;
    if gate.wrong >= FREE_TRIES {
        let doublings = (gate.wrong - FREE_TRIES).min(10);
        gate.wait_until = Some(Instant::now() + FIRST_WAIT * 2u32.pow(doublings));
    }
    drop(gate);
    audit::record(Event::Changed, "a wrong admin PIN was given on the Company lock page");
    Err("That is not the admin PIN.".into())
}

/// The Company lock page's view.
pub fn status() -> Value {
    let lock = load();
    let open_for = gate().open_until.and_then(|until| until.checked_duration_since(Instant::now())).map(|d| d.as_secs());
    json!({
        "locked": lock.is_some(),
        "since": lock.as_ref().map(|l| l.since),
        "devices": lock.as_ref().map(|l| l.devices.clone()).unwrap_or_default(),
        "hosts": lock.as_ref().map(|l| l.hosts.clone()).unwrap_or_default(),
        "openFor": if lock.is_some() { open_for } else { None },
        "admin": admin_state(),
    })
}

/// Whether OwnDesk is a device admin (Android), which keeps it from being
/// uninstalled until that is switched off: "active", "inactive" or "none".
fn admin_state() -> &'static str {
    #[cfg(target_os = "android")]
    return match crate::keystore::device_admin("status").as_deref() {
        Ok("active") => "active",
        _ => "inactive",
    };
    #[cfg(not(target_os = "android"))]
    "none"
}

/// Locks the phone: `devices` may control it, unattended; `hosts` are the PCs
/// its app keeps. Everything else of those is removed, and any pending
/// pairing code is withdrawn.
pub fn set(pin: &str, devices: &[String], hosts: &[String]) -> Result<(), String> {
    if locked() {
        return Err("This phone is already locked.".into());
    }
    check_new_pin(pin)?;
    if devices.is_empty() {
        return Err("Choose at least one device that may control this phone, or nobody could support it.".into());
    }
    let known: Vec<String> = store::load_devices().iter().map(|d| d.id.clone()).collect();
    if let Some(unknown) = devices.iter().find(|d| !known.contains(d)) {
        return Err(format!("{unknown} is not paired with this phone."));
    }
    store::update_devices(|list| {
        list.retain(|d| devices.contains(&d.id));
        for device in list.iter_mut() {
            device.perms.control = true;
            device.perms.unattended = true;
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    crate::store::change_hosts(|list| list.retain(|h| hosts.contains(&h.id))).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(dir().join("pairing.json"));

    let salt = store::random_bytes::<16>();
    let lock = Lock {
        salt: store::b64(&salt),
        hash: store::b64(&hash(pin, &salt)),
        devices: devices.to_vec(),
        hosts: hosts.to_vec(),
        since: store::now_secs(),
    };
    store::write_atomic(&path(), &serde_json::to_vec(&lock).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    store::write_atomic(&marker(), b"").map_err(|e| e.to_string())?;
    gate().open_until = None;
    audit::record(
        Event::Changed,
        &format!("this phone was locked for {} device(s) and {} PC(s)", devices.len(), hosts.len()),
    );
    Ok(())
}

/// Opens the settings for a few minutes.
pub fn unlock_for_a_while(pin: &str) -> Result<u64, String> {
    let lock = load().ok_or("This phone is not locked.")?;
    check_pin(&lock, pin)?;
    gate().open_until = Some(Instant::now() + OPEN_FOR);
    audit::record(Event::Changed, "the Company lock settings were opened with the admin PIN");
    Ok(OPEN_FOR.as_secs())
}

pub fn shut() {
    gate().open_until = None;
}

/// Removes the lock (with the PIN).
pub fn remove(pin: &str) -> Result<(), String> {
    let lock = load().ok_or("This phone is not locked.")?;
    check_pin(&lock, pin)?;
    std::fs::remove_file(path()).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(marker());
    gate().open_until = None;
    audit::record(Event::Changed, "the Company lock was removed with the admin PIN");
    Ok(())
}

/// After a restart: note what someone with the phone did while the app was
/// away (the Android side leaves a mark when its device admin is switched off).
pub fn note_tampering() {
    let off = dir().join("admin-off");
    if off.exists() {
        let _ = std::fs::remove_file(&off);
        if locked() {
            audit::record(Event::Changed, "OwnDesk's device admin was switched off on the phone (it can now be uninstalled)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_pins_are_refused() {
        assert!(check_new_pin("12345").is_err(), "too short");
        assert!(check_new_pin("111111").is_err(), "all the same");
        assert!(check_new_pin("123456").is_err(), "a run");
        assert!(check_new_pin("6789012").is_err(), "a run that wraps");
        assert!(check_new_pin("12 3456").is_err(), "a space");
        assert!(check_new_pin("418273").is_ok());
        assert!(check_new_pin("Office-4182").is_ok(), "letters are fine");
    }

    /// The whole flow, in a folder of its own: lock, refuse, wrong PINs,
    /// a while unlocked, and removing it. (One test: the folders are
    /// process-wide settings.)
    #[test]
    fn locking_freezes_the_phone_until_the_pin_is_given() {
        let base = std::env::temp_dir().join(format!("owndesk-lock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("host")).unwrap();
        // SAFETY: no other test here reads these.
        unsafe {
            std::env::set_var("OWNDESK_CLIENT_DATA", &base);
            std::env::set_var("OWNDESK_DATA", base.join("host"));
        }
        let device = |id: &str| store::Device {
            id: id.into(),
            name: format!("device {id}"),
            public_key: String::new(),
            perms: store::Perms { control: false, clipboard: true, files: false, unattended: false, browse: false },
            paired: 1,
            last_seen: None,
            last_ip: None,
        };
        store::update_devices(|list| {
            list.extend([device("aa"), device("bb")]);
            Ok(())
        })
        .unwrap();
        let host = |id: &str| json!({ "id": id, "name": id, "addresses": [], "port": 8080, "device_name": "x",
            "perms": { "control": true, "clipboard": true, "files": true, "unattended": true }, "paired": 1 });
        std::fs::write(base.join("hosts.json"), serde_json::to_vec(&json!([host("pc1"), host("pc2")])).unwrap()).unwrap();
        std::fs::write(base.join("host").join("pairing.json"), b"{}").unwrap();

        assert!(!locked() && guard().is_ok(), "not locked to start with");
        assert!(set("418273", &[], &["pc1".into()]).is_err(), "somebody must be able to support it");
        assert!(set("418273", &["zz".into()], &[]).is_err(), "only paired devices");
        assert!(set("111111", &["aa".into()], &[]).is_err(), "weak PIN");
        set("418273", &["aa".into()], &["pc1".into()]).unwrap();

        assert!(locked() && guard().is_err(), "changes are refused");
        assert!(base.join("host").join("locked").exists(), "the Android side's marker");
        assert!(!base.join("host").join("pairing.json").exists(), "a pending pairing code is withdrawn");
        let devices = store::load_devices();
        assert_eq!(devices.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["aa"], "others are removed");
        assert!(devices[0].perms.control && devices[0].perms.unattended && devices[0].perms.clipboard, "control and unattended, the rest kept");
        assert_eq!(crate::store::load_hosts().iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), ["pc1"]);
        assert!(set("418273", &["aa".into()], &[]).is_err(), "already locked");

        assert!(unlock_for_a_while("000000").is_err());
        assert!(guard().is_err(), "a wrong PIN opens nothing");
        assert_eq!(unlock_for_a_while("418273").unwrap(), OPEN_FOR.as_secs());
        assert!(guard().is_ok(), "open for a while");
        shut();
        assert!(guard().is_err(), "and shut again");

        // Too many wrong PINs: even the right one waits.
        for _ in 0..FREE_TRIES {
            let _ = unlock_for_a_while("999999");
        }
        let refused = unlock_for_a_while("418273").unwrap_err();
        assert!(refused.contains("Try again in"), "{refused}");
        gate().wait_until = None;
        gate().wrong = 0;

        assert!(remove("123123").is_err());
        assert!(locked());
        remove("418273").unwrap();
        assert!(!locked() && guard().is_ok() && !base.join("host").join("locked").exists(), "unlocked for good");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_hash_depends_on_pin_and_salt() {
        let a = hash("418273", b"salt-one");
        assert_eq!(a, hash("418273", b"salt-one"));
        assert_ne!(a, hash("418274", b"salt-one"));
        assert_ne!(a, hash("418273", b"salt-two"));
    }
}
