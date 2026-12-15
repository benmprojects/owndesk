//! This device's identity and the hosts it is paired with, in
//! `%APPDATA%\owndesk-client` (Linux: `~/.local/share/owndesk-client`).
//!
//! * `identity.bin`: the Ed25519 private key (PKCS#8), encrypted with DPAPI
//!   for the signed-in Windows user, or on Android with an AES key that never
//!   leaves the Android Keystore. One key for every host; each host knows
//!   this device by the first 8 bytes of SHA-256(public key).
//!
//! On Android the folder is the app's private data folder. On Linux there is
//! no keyring every desktop has, so the key is kept the way SSH keeps its
//! own: a file only this user can read, in a folder only this user can open.
//! * `hosts.json`: paired hosts, keyed by certificate fingerprint.

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};

static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Sets the data folder (Android: the app's private folder, from Tauri).
#[cfg_attr(not(mobile), allow(dead_code))]
pub fn init_dir(path: PathBuf) {
    let _ = DIR.set(path);
}

pub fn dir() -> PathBuf {
    let base = if let Ok(dir) = std::env::var("OWNDESK_CLIENT_DATA") {
        PathBuf::from(dir)
    } else if let Some(dir) = DIR.get() {
        dir.clone()
    } else {
        default_dir()
    };
    let _ = std::fs::create_dir_all(&base);
    // Linux: the key in here is protected by who may open the folder.
    #[cfg(all(unix, not(target_os = "android")))]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700));
    }
    base
}

#[cfg(not(all(unix, not(target_os = "android"))))]
fn default_dir() -> PathBuf {
    PathBuf::from(std::env::var("APPDATA").unwrap_or_else(|_| ".".into())).join("owndesk-client")
}

/// `$XDG_DATA_HOME/owndesk-client`, which is `~/.local/share/owndesk-client`
/// unless the person has moved it.
#[cfg(all(unix, not(target_os = "android")))]
fn default_dir() -> PathBuf {
    let base = match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".local").join("share"),
    };
    base.join("owndesk-client")
}

pub fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn sha256(bytes: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().to_vec()
}

fn write_atomic(path: &PathBuf, bytes: &[u8]) -> Result<()> {
    // A name of its own, so two writers at once cannot tear each other's file.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{n}", std::process::id()));
    let written = write_private(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(written?)
}

#[cfg(not(unix))]
fn write_private(path: &PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

/// A file only this user can read or change, from the moment it exists.
#[cfg(unix)]
fn write_private(path: &PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    file.write_all(bytes)
}

// ── key protection ──────────────────────────────────────────────────────────

/// Seals the device key for storage (DPAPI on Windows, Keystore on Android).
/// On Linux the file's own permissions are the protection (see the top of
/// this file), and the bytes are kept as they are behind a one-byte mark, so
/// a later version can seal them and still read these.
pub(crate) fn protect(data: &[u8]) -> Result<Vec<u8>> {
    #[cfg(windows)]
    return dpapi(data, true);
    #[cfg(target_os = "android")]
    return crate::keystore::wrap(data);
    #[cfg(all(unix, not(target_os = "android")))]
    return Ok([&[PLAIN][..], data].concat());
    #[cfg(not(any(windows, unix)))]
    return Err(anyhow!("no key protection on this platform: {}", data.len()));
}

pub(crate) fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
    #[cfg(windows)]
    return dpapi(data, false);
    #[cfg(target_os = "android")]
    return crate::keystore::unwrap(data);
    #[cfg(all(unix, not(target_os = "android")))]
    return match data.split_first() {
        Some((&PLAIN, rest)) => Ok(rest.to_vec()),
        _ => Err(anyhow!("the saved key is in a form this version does not know")),
    };
    #[cfg(not(any(windows, unix)))]
    return Err(anyhow!("no key protection on this platform: {}", data.len()));
}

/// Linux: the first byte of a key kept as it is.
#[cfg(all(unix, not(target_os = "android")))]
const PLAIN: u8 = 1;

#[cfg(windows)]
fn dpapi(data: &[u8], seal: bool) -> Result<Vec<u8>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if seal {
            CryptProtectData(&input, windows::core::w!("owndesk client"), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        } else {
            CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        }
        .map_err(|e| anyhow!("DPAPI failed: {e}"))?;
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData as *mut _)));
        Ok(out)
    }
}

// ── identity ────────────────────────────────────────────────────────────────

pub struct Identity {
    pair: Ed25519KeyPair,
}

impl Identity {
    /// Loads this device's key, creating it on first run.
    pub fn load() -> Result<Identity> {
        let path = dir().join("identity.bin");
        let pkcs8 = match std::fs::read(&path) {
            Ok(sealed) => unprotect(&sealed).context("could not unlock this device's key")?,
            // Only when there is no key yet. A key that is there but could not
            // be read just now (a scan, a lock, a permissions slip) must not be
            // replaced: every pairing hangs off it.
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("could not read this device's key ({})", path.display()));
            }
            Err(_) => {
                let rng = ring::rand::SystemRandom::new();
                let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| anyhow!("could not make a key"))?;
                write_atomic(&path, &protect(pkcs8.as_ref())?)?;
                pkcs8.as_ref().to_vec()
            }
        };
        let pair = Ed25519KeyPair::from_pkcs8(&pkcs8).map_err(|_| anyhow!("this device's key file is damaged"))?;
        Ok(Identity { pair })
    }

    pub fn public_key(&self) -> Vec<u8> {
        self.pair.public_key().as_ref().to_vec()
    }

    /// How hosts know this device.
    pub fn device_id(&self) -> String {
        sha256(&self.public_key())[..8].iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.pair.sign(message).as_ref().to_vec()
    }
}

// ── hosts ───────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Perms {
    pub control: bool,
    pub clipboard: bool,
    pub files: bool,
    pub unattended: bool,
    /// The file manager: look through the PC's folders and change what is in
    /// them. A PC from before this existed doesn't mention it, which reads
    /// as off.
    #[serde(default)]
    pub browse: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Host {
    /// The host's certificate fingerprint (SHA-256, base64url): its identity.
    pub id: String,
    /// What the host calls itself; the person can rename it here.
    pub name: String,
    /// Addresses to try, best first (LAN, then Tailscale).
    pub addresses: Vec<String>,
    pub port: u16,
    /// The name this device paired under (shown on the host).
    pub device_name: String,
    pub perms: Perms,
    pub paired: u64,
    #[serde(default)]
    pub last_connected: Option<u64>,
    /// The address that worked last, tried first next time.
    #[serde(default)]
    pub last_address: Option<String>,
    /// The host's rendezvous server, for when no address answers (the device
    /// is on another network). The host tells paired devices about it.
    #[serde(default)]
    pub rendezvous: Option<Rendezvous>,
    /// "windows" or "android", as the host last said.
    #[serde(default)]
    pub os: Option<String>,
    /// How to wake it from sleep (its network adapters), as it last said.
    #[serde(default)]
    pub wake: Vec<crate::wol::WakeAddress>,
}

/// A rendezvous server and its key (sealed like this device's own key).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rendezvous {
    pub url: String,
    /// Sealed, base64url.
    key: String,
}

impl Rendezvous {
    pub fn new(url: &str, key: &str) -> Result<Rendezvous> {
        use crate::phonehost::rendezvous::{tidy_key, tidy_url};
        Ok(Rendezvous { url: tidy_url(url)?, key: b64(&protect(tidy_key(key)?.as_bytes())?) })
    }

    pub fn key(&self) -> Result<String> {
        let sealed = URL_SAFE_NO_PAD.decode(&self.key).map_err(|_| anyhow!("the saved server key is damaged"))?;
        String::from_utf8(unprotect(&sealed)?).map_err(|_| anyhow!("the saved server key is damaged"))
    }

    /// From a host's reply (`{"url": …, "key": …}`); `None` if it has none.
    pub fn from_reply(value: &serde_json::Value) -> Option<Rendezvous> {
        Rendezvous::new(value["url"].as_str()?, value["key"].as_str()?).ok()
    }
}

fn hosts_path() -> PathBuf {
    dir().join("hosts.json")
}

pub fn load_hosts() -> Vec<Host> {
    std::fs::read(hosts_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Changes the paired list as one step: read, change, save. Windows of the
/// app share one list, and two changes at once (a sign-in noting its address
/// while another window pairs or forgets a PC) must not undo each other.
/// Nothing is saved if the list is there but cannot be read: an unreadable
/// list must not be replaced by an empty one.
pub fn change_hosts<T>(change: impl FnOnce(&mut Vec<Host>) -> T) -> Result<T> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut hosts: Vec<Host> = match std::fs::read(hosts_path()) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("the list of paired PCs is damaged")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).context("could not read the list of paired PCs"),
    };
    let out = change(&mut hosts);
    write_atomic(&hosts_path(), &serde_json::to_vec_pretty(&hosts)?)?;
    Ok(out)
}

pub fn find_host(id: &str) -> Result<Host> {
    load_hosts().into_iter().find(|h| h.id == id).ok_or_else(|| anyhow!("that PC is not in the list any more"))
}

pub fn update_host(id: &str, change: impl FnOnce(&mut Host)) -> Result<()> {
    if !load_hosts().iter().any(|h| h.id == id) {
        return Ok(()); // forgotten meanwhile: nothing to change, nothing to write
    }
    change_hosts(|hosts| {
        if let Some(host) = hosts.iter_mut().find(|h| h.id == id) {
            change(host);
        }
    })
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// What this device calls itself when pairing (defaults to the PC's name).
pub fn device_name() -> String {
    std::fs::read_to_string(dir().join("device-name.txt"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if cfg!(target_os = "android") {
                "Android phone (app)".into()
            } else {
                format!("{} (app)", std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into()))
            }
        })
}

pub fn set_device_name(name: &str) -> Result<()> {
    write_atomic(&dir().join("device-name.txt"), name.trim().as_bytes())
}

// ── pairing links ───────────────────────────────────────────────────────────

/// What a pairing QR code or link holds.
#[derive(Debug, PartialEq, Eq)]
pub struct PairingLink {
    pub code: String,
    pub fingerprint: String,
    pub host: String,
    pub addresses: Vec<String>,
    pub port: u16,
    /// The host's rendezvous server and its key (`rv=` and `rk=`), if any.
    pub rendezvous: Option<(String, String)>,
}

/// Parses `https://<address>:<port>/#pair=<code>&fp=<fp>&host=<name>&alt=<a>,<b>`
/// (and `&rv=<server>&rk=<key>` when the host has a rendezvous server).
/// Undoes %XX escapes (a phone's name in a pairing link may have spaces).
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_link(text: &str) -> Result<PairingLink> {
    let text = text.trim();
    let rest = text.strip_prefix("https://").ok_or_else(|| anyhow!("that is not an OwnDesk pairing link"))?;
    let (authority, fragment) = rest.split_once('#').ok_or_else(|| anyhow!("the pairing link is incomplete"))?;
    let authority = authority.trim_end_matches('/');
    let (address, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (addr, port) = v6.split_once("]:").ok_or_else(|| anyhow!("bad address in the link"))?;
        (addr.to_string(), port)
    } else {
        let (addr, port) = authority.rsplit_once(':').ok_or_else(|| anyhow!("the link has no port"))?;
        (addr.to_string(), port)
    };
    let port: u16 = port.parse().map_err(|_| anyhow!("bad port in the link"))?;
    let mut link = PairingLink {
        code: String::new(),
        fingerprint: String::new(),
        host: String::new(),
        addresses: vec![address],
        port,
        rendezvous: None,
    };
    let (mut server, mut server_key) = (None, None);
    for pair in fragment.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "pair" => link.code = value.to_string(),
            "fp" => link.fingerprint = value.to_string(),
            "host" => link.host = percent_decode(value),
            "alt" => link.addresses.extend(value.split(',').filter(|a| !a.is_empty()).map(str::to_string)),
            "rv" => server = Some(percent_decode(value)),
            "rk" => server_key = Some(value.to_string()),
            _ => {}
        }
    }
    link.rendezvous = server.zip(server_key);
    if link.code.is_empty() || link.fingerprint.is_empty() {
        return Err(anyhow!("the pairing link is missing its code or fingerprint"));
    }
    if link.host.is_empty() {
        link.host = link.addresses[0].clone();
    }
    let mut seen = std::collections::HashSet::new();
    link.addresses.retain(|a| seen.insert(a.clone()));
    Ok(link)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pairing_links() {
        let link = parse_link("https://192.168.1.20:8094/#pair=abc&fp=FP_1&host=DESK-PC&alt=100.1.2.3,192.168.1.20").unwrap();
        assert_eq!(
            link,
            PairingLink {
                code: "abc".into(),
                fingerprint: "FP_1".into(),
                host: "DESK-PC".into(),
                addresses: vec!["192.168.1.20".into(), "100.1.2.3".into()],
                port: 8094,
                rendezvous: None,
            }
        );
        let away = parse_link("https://192.168.1.20:8080/#pair=abc&fp=FP_1&host=PC&rv=rv.example.workers.dev&rk=0123456789abcdef").unwrap();
        assert_eq!(away.rendezvous, Some(("rv.example.workers.dev".to_string(), "0123456789abcdef".to_string())));
        // Half a server setting is no setting.
        assert_eq!(parse_link("https://x:1/#pair=a&fp=b&rv=rv.example.com").unwrap().rendezvous, None);
        let v6 = parse_link("https://[fd7a::1]:8080/#pair=c&fp=f").unwrap();
        assert_eq!(v6.addresses, vec!["fd7a::1"]);
        assert_eq!(v6.host, "fd7a::1");
        assert!(parse_link("http://x:1/#pair=a&fp=b").is_err());
        assert!(parse_link("https://x:1/#fp=b").is_err());
    }
}
