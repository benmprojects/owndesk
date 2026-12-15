//! The company lock: a device set up by IT for remote support.
//!
//! Locking freezes what the device allows: the devices that may control it
//! (each with control and unattended access, so nobody need be at it) and,
//! on a phone or Linux computer, the PCs its own app may connect to. Others
//! are removed. From then on the host stays on, and every change (pairing,
//! removing a device, permissions, the name, turning the host off, the
//! rendezvous server, adding or forgetting a PC) needs the admin PIN, which
//! opens the settings for a few minutes. Removing the lock needs the PIN too.
//!
//! This is the shared engine. It lives beside the host's own `store.rs` and
//! `audit.rs` and is reached as `super::store` / `super::audit` from both the
//! PC host crate (where it is `crate::lock`) and the app's phone/Linux host
//! (where it is `phonehost::lock`, included by path). The outbound-PC list is
//! the app's own concern and is trimmed by the caller there; the engine only
//! records it.
//!
//! What an app can't stop without more rights than an ordinary program has:
//! someone who already administers the machine turning the host off at the
//! service manager, deleting its files, or uninstalling it. On Android a
//! device admin raises that bar; on a PC or Linux it is the service and its
//! file permissions. Whatever gets past that is written to the log when the
//! host next runs, and the device drops offline for IT.
//!
//! Files in the host's folder: `lock.json` (the PIN's salted hash and the
//! lists), `lock-open` (when the settings were last opened with the PIN, as a
//! Unix-millisecond expiry — the host clears it on startup, so a restart shuts
//! the settings again), `lock-tries` (the wrong-PIN count and wait, so the
//! slowdown survives a restart and works across the PC host's separate elevated
//! helper), and `locked` (an empty marker the Android side reads: it hides the
//! notification's Stop button and brings the host back after a restart).

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    /// Devices that may control this device.
    pub devices: Vec<String>,
    /// PCs (saved hosts, by id) this device's app may connect to. Empty where
    /// there is no outbound list (the PC host).
    pub hosts: Vec<String>,
    pub since: u64,
}

/// The host's folder. In the app (a phone's or Linux computer's host) it is
/// the `host` folder in the app's own data, asked of the app's store: the
/// host's `store::data_dir()` keeps the first answer it gives, and the lock is
/// asked about (at startup, by the window, by commands) before the app has
/// told the host's store where its folder is. On the PC host it is
/// `data_dir()` itself.
fn dir() -> PathBuf {
    #[cfg(owndesk_app)]
    let dir = crate::store::dir().join("host");
    #[cfg(not(owndesk_app))]
    let dir = store::data_dir().to_path_buf();
    dir
}

fn path() -> PathBuf {
    dir().join("lock.json")
}

fn marker() -> PathBuf {
    dir().join("locked")
}

fn open_path() -> PathBuf {
    dir().join("lock-open")
}

fn tries_path() -> PathBuf {
    dir().join("lock-tries")
}

pub fn load() -> Option<Lock> {
    serde_json::from_slice(&std::fs::read(path()).ok()?).ok()
}

/// Whether this device is locked by IT.
pub fn locked() -> bool {
    path().exists()
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
}

/// When the settings are open until (Unix ms), if they are.
fn open_until() -> Option<u128> {
    std::fs::read_to_string(open_path()).ok()?.trim().parse::<u128>().ok()
}

/// The settings are open: not locked, or the PIN was given a moment ago.
pub fn open() -> bool {
    !locked() || open_until().is_some_and(|until| now_ms() < until)
}

/// Called when the host starts: a restart shuts the settings again. The
/// wrong-PIN slowdown (`lock-tries`) is left in place on purpose.
pub fn clear_session() {
    let _ = std::fs::remove_file(open_path());
}

pub const LOCKED: &str = "This device is locked by your IT team. Unlock the settings with the admin PIN first (Company lock).";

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

/// The wrong-PIN count and wait, kept on disk so the slowdown survives a
/// restart and is shared across the PC host's separate elevated helper.
#[derive(Serialize, Deserialize, Default)]
struct Tries {
    wrong: u32,
    /// When the next try is allowed (Unix ms); 0 means no wait.
    wait_until: u128,
}

fn load_tries() -> Tries {
    std::fs::read(tries_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_tries(tries: &Tries) {
    if let Ok(bytes) = serde_json::to_vec(tries) {
        let _ = store::write_atomic(&tries_path(), &bytes);
    }
}

fn clear_tries() {
    let _ = std::fs::remove_file(tries_path());
}

/// Checks the PIN, with a growing wait after too many wrong ones.
fn check_pin(lock: &Lock, pin: &str) -> Result<(), String> {
    let mut tries = load_tries();
    if tries.wait_until != 0 {
        let now = now_ms();
        if now < tries.wait_until {
            return Err(format!("Too many wrong PINs. Try again in {} s.", (tries.wait_until - now) / 1000 + 1));
        }
    }
    let salt = store::unb64(&lock.salt).map_err(|e| e.to_string())?;
    let expected = store::unb64(&lock.hash).map_err(|e| e.to_string())?;
    if store::same(&hash(pin, &salt), &expected) {
        clear_tries();
        return Ok(());
    }
    tries.wrong += 1;
    if tries.wrong >= FREE_TRIES {
        let doublings = (tries.wrong - FREE_TRIES).min(10);
        tries.wait_until = now_ms() + FIRST_WAIT.as_millis() * 2u128.pow(doublings);
    }
    save_tries(&tries);
    audit::record(Event::Changed, "a wrong admin PIN was given on the Company lock page");
    Err("That is not the admin PIN.".into())
}

/// The Company lock page's view.
pub fn status() -> Value {
    let lock = load();
    let open_for = open_until().and_then(|until| until.checked_sub(now_ms())).map(|ms| (ms / 1000) as u64);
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

/// Locks this device: `devices` may control it, unattended; `hosts` are the
/// PCs its app keeps (recorded here; the caller trims its own saved-host list).
/// Everything else of those is removed, and any pending pairing code is
/// withdrawn.
pub fn set(pin: &str, devices: &[String], hosts: &[String]) -> Result<(), String> {
    if locked() {
        return Err("This device is already locked.".into());
    }
    check_new_pin(pin)?;
    if devices.is_empty() {
        return Err("Choose at least one device that may control this, or nobody could support it.".into());
    }
    let known: Vec<String> = store::load_devices().iter().map(|d| d.id.clone()).collect();
    if let Some(unknown) = devices.iter().find(|d| !known.contains(d)) {
        return Err(format!("{unknown} is not paired with this device."));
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
    let _ = std::fs::remove_file(open_path());
    clear_tries();
    audit::record(
        Event::Changed,
        &format!("this device was locked for {} device(s) and {} PC(s)", devices.len(), hosts.len()),
    );
    Ok(())
}

/// Opens the settings for a few minutes.
pub fn unlock_for_a_while(pin: &str) -> Result<u64, String> {
    let lock = load().ok_or("This device is not locked.")?;
    check_pin(&lock, pin)?;
    let until = now_ms() + OPEN_FOR.as_millis();
    store::write_atomic(&open_path(), until.to_string().as_bytes()).map_err(|e| e.to_string())?;
    audit::record(Event::Changed, "the Company lock settings were opened with the admin PIN");
    Ok(OPEN_FOR.as_secs())
}

pub fn shut() {
    let _ = std::fs::remove_file(open_path());
}

/// Removes the lock (with the PIN).
pub fn remove(pin: &str) -> Result<(), String> {
    let lock = load().ok_or("This device is not locked.")?;
    check_pin(&lock, pin)?;
    std::fs::remove_file(path()).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(marker());
    let _ = std::fs::remove_file(open_path());
    clear_tries();
    audit::record(Event::Changed, "the Company lock was removed with the admin PIN");
    Ok(())
}

/// After a restart: note what someone with the device did while the app was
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

    #[test]
    fn the_hash_depends_on_pin_and_salt() {
        let a = hash("418273", b"salt-one");
        assert_eq!(a, hash("418273", b"salt-one"));
        assert_ne!(a, hash("418274", b"salt-one"));
        assert_ne!(a, hash("418273", b"salt-two"));
    }
}

/// The whole-flow test writes real files, so it runs in the app crate only
/// (its `data_dir()` resolves per the test's env; in the PC host crate's test
/// binary other tests memoise `data_dir()` first). The engine is the same code
/// in both crates.
#[cfg(all(test, owndesk_app))]
mod flow {
    use super::*;

    /// The whole flow, in a folder of its own: lock, refuse, wrong PINs,
    /// a while unlocked, and removing it. (One test: the folders are
    /// process-wide settings.)
    #[test]
    fn locking_freezes_the_device_until_the_pin_is_given() {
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
        let locked_lock = load().unwrap();
        assert_eq!(locked_lock.hosts, ["pc1"], "the kept PCs are recorded");
        assert!(set("418273", &["aa".into()], &[]).is_err(), "already locked");

        assert!(unlock_for_a_while("000000").is_err());
        assert!(guard().is_err(), "a wrong PIN opens nothing");
        assert_eq!(unlock_for_a_while("418273").unwrap(), OPEN_FOR.as_secs());
        assert!(guard().is_ok(), "open for a while");
        shut();
        assert!(guard().is_err(), "and shut again");

        // A restart shuts the settings: open, then clear the session.
        assert_eq!(unlock_for_a_while("418273").unwrap(), OPEN_FOR.as_secs());
        assert!(guard().is_ok());
        clear_session();
        assert!(guard().is_err(), "a restart shuts it");

        // Too many wrong PINs: even the right one waits, and it survives a
        // "restart" (the wait is on disk).
        for _ in 0..FREE_TRIES {
            let _ = unlock_for_a_while("999999");
        }
        let refused = unlock_for_a_while("418273").unwrap_err();
        assert!(refused.contains("Try again in"), "{refused}");
        clear_tries();

        assert!(remove("123123").is_err());
        assert!(locked());
        remove("418273").unwrap();
        assert!(!locked() && guard().is_ok() && !base.join("host").join("locked").exists(), "unlocked for good");
        let _ = std::fs::remove_dir_all(&base);
    }
}
