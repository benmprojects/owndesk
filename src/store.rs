//! Where the host keeps its identity and the devices allowed to connect.
//!
//! One folder holds everything:
//!   * `host.cer` / `host.key`: the host's TLS certificate and its private key
//!     (the key encrypted with Windows DPAPI). The certificate's SHA-256
//!     fingerprint is the host's identity, and clients pin it.
//!   * `devices.json`: paired devices, each with a public key and permissions.
//!   * `pairing.json`: the one pending pairing code, stored only as a hash.
//!   * `audit.log`: one JSON line per security event.
//!
//! Elevated processes (the service, its LocalSystem helper, an administrator
//! terminal) use `%ProgramData%\owndesk`, owned by and open to Administrators
//! and SYSTEM only (see `folder.rs`). An ordinary user's host uses `%LOCALAPPDATA%\owndesk`. Setting
//! `OWNDESK_DATA` overrides both, for testing.
//!
//! The phone app shares this file (as `phonehost::store`): there the folder,
//! the host's name and the key sealing come from `set_platform`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// What a host on another platform (the phone app) supplies: its data folder,
/// its name, and how to seal and unseal the host key.
pub struct Platform {
    pub data_dir: PathBuf,
    pub host_name: fn() -> String,
    pub seal: fn(&[u8]) -> Result<Vec<u8>>,
    pub unseal: fn(&[u8]) -> Result<Vec<u8>>,
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

/// Phone app: call once, before anything else touches the store.
#[allow(dead_code)]
pub fn set_platform(platform: Platform) {
    let _ = std::fs::create_dir_all(&platform.data_dir);
    let _ = PLATFORM.set(platform);
}

/// The name devices see for this host (the PC's computer name).
pub fn host_name() -> String {
    if let Some(p) = PLATFORM.get() {
        return (p.host_name)();
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "OwnDesk host".into())
}

/// Whether this process runs elevated (or as LocalSystem).
#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

/// Whether this process runs elevated (or as LocalSystem).
#[cfg(windows)]
pub fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

static FORCE_MACHINE_WIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The service's LocalSystem helper always uses the machine-wide folder (the
/// one `owndesk pair` writes in an administrator terminal), whatever its
/// token reports. Call before anything else touches the data folder.
pub fn use_machine_wide() {
    FORCE_MACHINE_WIDE.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// True when the data lives in the machine-wide, administrator-only folder.
pub fn machine_wide() -> bool {
    std::env::var_os("OWNDESK_DATA").is_none()
        && (FORCE_MACHINE_WIDE.load(std::sync::atomic::Ordering::SeqCst) || is_elevated())
}

/// The Windows host's keeper of the machine-wide folder (`folder::guard`):
/// it creates the folder closed to everyone but Administrators and SYSTEM, or
/// closes one that is already there. Set once, before the folder is used.
static GUARD: OnceLock<fn(&Path)> = OnceLock::new();

#[allow(dead_code)] // the phone app has no such folder
pub fn set_guard(guard: fn(&Path)) {
    let _ = GUARD.set(guard);
}

/// The data folder, created (and closed, if machine-wide) on first use.
pub fn data_dir() -> &'static Path {
    DATA_DIR.get_or_init(|| {
        if let Some(p) = PLATFORM.get() {
            return p.data_dir.clone();
        }
        let dir = if let Some(dir) = std::env::var_os("OWNDESK_DATA") {
            PathBuf::from(dir)
        } else if machine_wide() {
            let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
            PathBuf::from(base).join("owndesk")
        } else {
            let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
            PathBuf::from(base).join("owndesk")
        };
        if machine_wide()
            && let Some(guard) = GUARD.get()
        {
            guard(&dir);
        }
        let _ = std::fs::create_dir_all(&dir);
        dir
    })
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn unb64(text: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text.trim()).map_err(|_| anyhow!("not valid base64url"))
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Cryptographically random bytes from the operating system.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    use ring::rand::SecureRandom;
    let mut out = [0u8; N];
    ring::rand::SystemRandom::new().fill(&mut out).expect("the OS random source failed");
    out
}

/// Compares two byte strings in constant time.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Writes a file by writing a temporary copy and renaming it over the old one,
/// so a crash never leaves a half-written device list.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    // A name of its own, so two writers at once cannot tear each other's file.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{n}", std::process::id()));
    let written = std::fs::write(&tmp, bytes)
        .with_context(|| format!("could not write {}", tmp.display()))
        .and_then(|_| std::fs::rename(&tmp, path).with_context(|| format!("could not replace {}", path.display())));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Held while a file in the data folder is read, changed and written back, so
/// that two programs (or two requests) doing so at once take turns instead of
/// one undoing the other. Released when dropped.
pub fn lock(name: &str) -> Result<std::fs::File> {
    let path = data_dir().join(format!("{name}.lock"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("could not open {}", path.display()))?;
    file.lock().with_context(|| format!("could not lock {}", path.display()))?;
    Ok(file)
}

// ── DPAPI ───────────────────────────────────────────────────────────────────

/// Encrypts with DPAPI: machine scope for the machine-wide folder (only
/// processes on this PC can decrypt; the folder ACL limits it to admins), user
/// scope otherwise.
pub fn protect(plain: &[u8]) -> Result<Vec<u8>> {
    if let Some(p) = PLATFORM.get() {
        return (p.seal)(plain);
    }
    dpapi(plain, true)
}

pub fn unprotect(sealed: &[u8]) -> Result<Vec<u8>> {
    if let Some(p) = PLATFORM.get() {
        return (p.unseal)(sealed);
    }
    dpapi(sealed, false)
}

#[cfg(not(windows))]
fn dpapi(_data: &[u8], _seal: bool) -> Result<Vec<u8>> {
    bail!("no way to seal the host key on this platform (set_platform was not called)")
}

#[cfg(windows)]
fn dpapi(data: &[u8], seal: bool) -> Result<Vec<u8>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
        CryptUnprotectData,
    };
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let mut flags = CRYPTPROTECT_UI_FORBIDDEN;
    if machine_wide() {
        flags |= CRYPTPROTECT_LOCAL_MACHINE;
    }
    unsafe {
        if seal {
            CryptProtectData(&input, windows::core::w!("owndesk"), None, None, None, flags, &mut output)
        } else {
            CryptUnprotectData(&input, None, None, None, None, flags, &mut output)
        }
        .map_err(|e| anyhow!("DPAPI failed: {e}"))?;
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData as *mut _)));
        Ok(out)
    }
}

// ── devices ─────────────────────────────────────────────────────────────────

/// What a paired device may do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Perms {
    /// Send mouse and keyboard input (otherwise view only).
    pub control: bool,
    /// Sync the clipboard (Phase 4).
    pub clipboard: bool,
    /// Transfer files (Phase 4).
    pub files: bool,
    /// Connect without the person at the PC accepting.
    pub unattended: bool,
    /// Look through the PC's folders and copy, make, rename and delete files
    /// anywhere the signed-in person can (the file manager). Off unless it is
    /// turned on for the device: a pairing made before this existed has it off.
    #[serde(default)]
    pub browse: bool,
}

impl Perms {
    pub fn describe(&self) -> String {
        let mut parts = vec![if self.control { "control" } else { "view only" }];
        if self.clipboard {
            parts.push("clipboard");
        }
        if self.files {
            parts.push("files");
        }
        if self.browse {
            parts.push("browse files");
        }
        parts.push(if self.unattended { "unattended" } else { "asks first" });
        parts.join(", ")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Device {
    /// First 8 bytes of SHA-256(public key), as hex.
    pub id: String,
    pub name: String,
    /// Ed25519 public key, base64url.
    pub public_key: String,
    pub perms: Perms,
    /// Unix seconds.
    pub paired: u64,
    #[serde(default)]
    pub last_seen: Option<u64>,
    #[serde(default)]
    pub last_ip: Option<String>,
}

pub fn device_id(public_key: &[u8]) -> String {
    sha256(public_key)[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn devices_path() -> PathBuf {
    data_dir().join("devices.json")
}

pub fn load_devices() -> Vec<Device> {
    std::fs::read(devices_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_devices(devices: &[Device]) -> Result<()> {
    write_atomic(&devices_path(), &serde_json::to_vec_pretty(devices)?)
}

/// Changes the device list as one step: read, change, save, with nobody else
/// able to save in between. (Without this, a sign-in noting "last seen" at the
/// moment a device is removed could write the removed device back.) Nothing is
/// saved if `change` fails, or if the list is there but cannot be read: an
/// unreadable list must not be replaced by an empty one.
pub fn update_devices<T>(change: impl FnOnce(&mut Vec<Device>) -> Result<T>) -> Result<T> {
    let _turn = lock("devices")?;
    let mut devices: Vec<Device> = match std::fs::read(devices_path()) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("the device list is damaged")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).context("could not read the device list"),
    };
    let out = change(&mut devices)?;
    save_devices(&devices)?;
    Ok(out)
}

pub fn find_device(id: &str) -> Option<Device> {
    load_devices().into_iter().find(|d| d.id == id)
}

/// Finds one device by id, id prefix (4+ characters) or exact name.
pub fn lookup<'a>(devices: &'a mut [Device], what: &str) -> Result<&'a mut Device> {
    let what = what.trim();
    let matches: Vec<usize> = devices
        .iter()
        .enumerate()
        .filter(|(_, d)| {
            d.id == what || (what.len() >= 4 && d.id.starts_with(what)) || d.name.eq_ignore_ascii_case(what)
        })
        .map(|(i, _)| i)
        .collect();
    match matches.as_slice() {
        [i] => Ok(&mut devices[*i]),
        [] => bail!("no paired device matches \"{what}\" (see `owndesk devices`)"),
        _ => bail!("\"{what}\" matches more than one device; use its id"),
    }
}

/// Keeps device names short and printable (they appear in prompts and logs).
pub fn clean_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).take(48).collect();
    let name = name.trim();
    if name.is_empty() { "Unnamed device".into() } else { name.into() }
}

// ── pending pairing ─────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pairing {
    /// SHA-256 of the one-time code, base64url. The code itself is never stored.
    pub code_hash: String,
    /// Unix seconds.
    pub expires: u64,
    /// What the device paired with this code may do.
    pub perms: Perms,
}

fn pairing_path() -> PathBuf {
    data_dir().join("pairing.json")
}

/// Creates a new pairing code (replacing any pending one). Returns the code.
pub fn new_pairing(perms: Perms, minutes: u64) -> Result<String> {
    let code = b64(&random_bytes::<16>());
    let pairing = Pairing { code_hash: b64(&sha256(code.as_bytes())), expires: now_secs() + minutes * 60, perms };
    write_atomic(&pairing_path(), &serde_json::to_vec(&pairing)?)?;
    Ok(code)
}

/// Uses up the pending pairing if `code` matches and it has not expired.
/// A wrong code leaves it in place (the caller rate-limits attempts).
pub fn take_pairing(code: &str) -> Option<Perms> {
    let path = pairing_path();
    let pairing: Pairing = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    if pairing.expires < now_secs() {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    let given = b64(&sha256(code.trim().as_bytes()));
    if !same(given.as_bytes(), pairing.code_hash.as_bytes()) {
        return None;
    }
    let _ = std::fs::remove_file(&path);
    Some(pairing.perms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writers_at_once_never_tear_a_file() {
        let dir = std::env::temp_dir().join(format!("owndesk-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("list.json");
        let writers: Vec<_> = (0..8u8)
            .map(|n| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let whole = vec![b'a' + n; 20_000];
                    for _ in 0..50 {
                        // Another writer's rename may be in the way for a moment; a torn file never is.
                        let _ = write_atomic(&path, &whole);
                        if let Ok(read) = std::fs::read(&path) {
                            assert!(read.len() == 20_000 && read.iter().all(|b| *b == read[0]), "a torn file was seen");
                        }
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, ["list.json"], "temporary files were left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_ids_are_stable_and_short() {
        let id = device_id(&[7u8; 32]);
        assert_eq!(id.len(), 16);
        assert_eq!(id, device_id(&[7u8; 32]));
        assert_ne!(id, device_id(&[8u8; 32]));
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("  Sam's\nphone \u{7}"), "Sam'sphone");
        assert_eq!(clean_name("   "), "Unnamed device");
        assert_eq!(clean_name(&"x".repeat(100)).len(), 48);
    }

    #[test]
    fn lookup_by_id_prefix_or_name() {
        let device = |id: &str, name: &str| Device {
            id: id.into(),
            name: name.into(),
            public_key: String::new(),
            perms: Perms::default(),
            paired: 0,
            last_seen: None,
            last_ip: None,
        };
        let mut list = vec![device("abcd111122223333", "Phone"), device("abce444455556666", "Laptop")];
        assert_eq!(lookup(&mut list, "abcd").unwrap().name, "Phone");
        assert_eq!(lookup(&mut list, "laptop").unwrap().id, "abce444455556666");
        assert!(lookup(&mut list, "abc").is_err()); // too short to be a prefix
        assert!(lookup(&mut list, "zzzz").is_err());
    }

    #[test]
    fn constant_time_compare() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"abcd"));
    }
}
