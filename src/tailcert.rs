//! HTTPS that a browser trusts, over Tailscale: `owndesk tailscale-cert on`.
//!
//! The host's own certificate is self-signed. The app pins it, but a browser
//! can't: it warns, and can't tell this PC from someone in the middle.
//! Tailscale can get a real certificate (from Let's Encrypt) for the PC's
//! Tailscale name, `<pc>.<tailnet>.ts.net`, and a browser that opens
//! `https://<that name>:8080/` checks it like any website's. `tls.rs` serves it
//! only to connections that ask for that name; the app and anything opening an
//! IP address still get the self-signed one.
//!
//! Off unless turned on, because every certificate is published in public
//! Certificate Transparency logs: turning this on makes the PC's Tailscale
//! name public. Not its address, and nothing that lets anyone in.
//!
//! In the data folder: `tailscale-https` (the marker that it is on),
//! `tailscale.crt` (the certificate chain), `tailscale.key` (its key, sealed
//! like the host key) and `tailscale-https.status` (the last problem, for
//! `owndesk tailscale-cert status` and the app). The serving process picks up
//! changes within seconds, and gets a new certificate when the one it has has
//! less than 30 days left (they last 90): it checks at start and daily.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{Value, json};

use crate::audit::{self, Event};
use crate::{store, tls};

/// A new certificate is fetched when the one in hand has less than this left.
const RENEW_WITHIN: u64 = 30 * 86400;
/// How often the serving process checks, when all is well.
const CHECK_EVERY: Duration = Duration::from_secs(86400);
/// How soon it tries again after a check failed.
const RETRY_AFTER: Duration = Duration::from_secs(3600);
/// How often it looks for the setting having been changed by another process.
const LOOK_EVERY: Duration = Duration::from_secs(10);

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn marker() -> PathBuf {
    store::data_dir().join("tailscale-https")
}

fn cert_path() -> PathBuf {
    store::data_dir().join("tailscale.crt")
}

fn key_path() -> PathBuf {
    store::data_dir().join("tailscale.key")
}

fn status_path() -> PathBuf {
    store::data_dir().join("tailscale-https.status")
}

/// Whether it has been turned on.
pub fn wanted() -> bool {
    marker().exists()
}

/// What the certificate in hand is for, and when it ends (Unix seconds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub name: String,
    pub expires: u64,
}

impl Info {
    /// The address to open in a browser.
    pub fn address(&self, port: u16) -> String {
        format!("https://{}:{port}/", self.name)
    }

    pub fn days_left(&self, now: u64) -> u64 {
        self.expires.saturating_sub(now) / 86400
    }
}

/// The name and end date of the first certificate in a PEM chain.
fn info_of(pem: &[u8]) -> Result<Info> {
    let leaf = CertificateDer::pem_slice_iter(pem).next().ok_or_else(|| anyhow!("no certificate in it"))??;
    let (_, cert) = x509_parser::parse_x509_certificate(leaf.as_ref()).map_err(|e| anyhow!("not a certificate: {e}"))?;
    let expires = u64::try_from(cert.validity().not_after.timestamp()).unwrap_or(0);
    let names = cert.subject_alternative_name().map_err(|e| anyhow!("unreadable names: {e}"))?;
    let name = names
        .and_then(|names| {
            names.value.general_names.iter().find_map(|n| match n {
                x509_parser::extensions::GeneralName::DNSName(name) => Some(name.to_ascii_lowercase()),
                _ => None,
            })
        })
        .ok_or_else(|| anyhow!("the certificate names no host"))?;
    Ok(Info { name, expires })
}

/// The certificate in hand, if there is one.
pub fn stored() -> Option<Info> {
    info_of(&std::fs::read(cert_path()).ok()?).ok()
}

/// Whether to ask Tailscale for a new certificate: there is none yet, it is
/// for another name (the PC was renamed in Tailscale), or it has less than
/// 30 days left.
pub fn needs_new(stored: Option<&Info>, name: &str, now: u64) -> bool {
    match stored {
        None => true,
        Some(info) => !info.name.eq_ignore_ascii_case(name) || info.expires <= now.saturating_add(RENEW_WITHIN),
    }
}

// ── asking Tailscale ────────────────────────────────────────────────────────

/// Tailscale's command-line program, if it is installed: the one in Program
/// Files, and no other. This runs it as LocalSystem, so it must be one only an
/// administrator could have put there. The search path is no guide (some
/// programs add folders to it that anyone may write to), and neither is an
/// environment variable; Windows itself is asked where Program Files is.
pub fn tailscale() -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath};
    let folder = unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let found = path.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(path.0 as *const _));
        found?
    };
    let exe = folder.join("Tailscale").join("tailscale.exe");
    exe.is_file().then_some(exe)
}

/// Whether Tailscale is installed (for the app's page).
pub fn installed() -> bool {
    tailscale().is_some()
}

/// Runs `tailscale <args>` and returns what it printed.
fn run(args: &[&str]) -> Result<Vec<u8>> {
    let output = std::process::Command::new(tailscale().ok_or_else(|| anyhow!("Tailscale is not installed on this PC"))?)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| anyhow!("could not run Tailscale: {e}"))?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        let said = said.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no reason given");
        bail!("Tailscale said: {said}");
    }
    Ok(output.stdout)
}

/// This PC's Tailscale name, from `tailscale status --json`.
pub fn tailnet_name() -> Result<String> {
    let status: Value = serde_json::from_slice(&run(&["status", "--json"])?).context("Tailscale's status was not readable")?;
    name_from_status(&status)
}

/// The PC's own name (`Self.DNSName`, without its final dot), once it is
/// clear the tailnet gives out certificates for it (`CertDomains`).
fn name_from_status(status: &Value) -> Result<String> {
    let name = status["Self"]["DNSName"].as_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
    if name.is_empty() {
        bail!("Tailscale is not connected on this PC, so it has no Tailscale name yet");
    }
    let domains: Vec<String> = status["CertDomains"]
        .as_array()
        .map(|all| all.iter().filter_map(Value::as_str).map(|d| d.trim_end_matches('.').to_ascii_lowercase()).collect())
        .unwrap_or_default();
    if domains.is_empty() {
        bail!(
            "HTTPS certificates are turned off for this tailnet. Turn on HTTPS on the DNS page of the Tailscale admin console, then try again"
        );
    }
    if !domains.contains(&name) {
        bail!("Tailscale does not offer a certificate for {name}");
    }
    Ok(name)
}

/// The certificate chain and the key, as PEM text, split out of one output.
fn split_pem(text: &str) -> (String, String) {
    let (mut certs, mut key) = (String::new(), String::new());
    let mut inside: Option<bool> = None; // Some(true) in a key, Some(false) in a certificate
    for line in text.lines().map(str::trim) {
        if let Some(label) = line.strip_prefix("-----BEGIN ") {
            inside = Some(label.contains("PRIVATE KEY"));
        }
        match inside {
            Some(true) => key.push_str(&format!("{line}\n")),
            Some(false) => certs.push_str(&format!("{line}\n")),
            None => {}
        }
        if line.starts_with("-----END ") {
            inside = None;
        }
    }
    (certs, key)
}

/// Checks that a chain and key go together, and gets them ready to serve.
fn ready(certs: &[u8], key: &[u8]) -> Result<(Info, tls::Named)> {
    let info = info_of(certs)?;
    let chain = CertificateDer::pem_slice_iter(certs).collect::<Result<Vec<_>, _>>().map_err(|e| anyhow!("bad certificate: {e:?}"))?;
    let key = PrivateKeyDer::from_pem_slice(key).map_err(|e| anyhow!("bad key: {e:?}"))?;
    let served = tls::certified_key(chain, key).context("the key does not match the certificate")?;
    Ok((info.clone(), (info.name, served)))
}

/// Asks Tailscale for a certificate for `name` that is good for more than 30
/// days, and stores it. Nothing is written in the clear: Tailscale prints the
/// certificate and key, and the key is sealed before it is saved.
fn fetch_and_store(name: &str) -> Result<Info> {
    let validity = format!("--min-validity={}h", RENEW_WITHIN / 3600 + 24);
    let printed = match run(&["cert", "--cert-file", "-", "--key-file", "-", validity.as_str(), name]) {
        // A Tailscale from before --min-validity: it renews by itself in the
        // last third of a certificate's life (30 days of 90) anyway.
        Err(e) if e.to_string().contains("min-validity") => run(&["cert", "--cert-file", "-", "--key-file", "-", name])?,
        other => other?,
    };
    let (certs, key) = split_pem(&String::from_utf8_lossy(&printed));
    let (info, _) = ready(certs.as_bytes(), key.as_bytes()).context("Tailscale's certificate could not be used")?;
    if !info.name.eq_ignore_ascii_case(name) {
        bail!("Tailscale gave a certificate for {} instead of {name}", info.name);
    }
    // Key first: until the certificate is replaced too, the serving process
    // sees a pair that doesn't match, and waits.
    store::write_atomic(&key_path(), &store::protect(key.as_bytes())?)?;
    store::write_atomic(&cert_path(), certs.as_bytes())?;
    Ok(info)
}

/// The stored certificate, ready to serve.
fn load() -> Result<(Info, tls::Named)> {
    let certs = std::fs::read(cert_path()).context("no certificate yet")?;
    let sealed = std::fs::read(key_path()).context("no key yet")?;
    let key = store::unprotect(&sealed).context("could not unlock tailscale.key")?;
    ready(&certs, &key)
}

// ── the last problem, for another process to show ───────────────────────────

fn set_problem(problem: Option<&str>) {
    if saved_problem().as_deref() == problem && status_path().exists() {
        return;
    }
    let _ = store::write_atomic(&status_path(), json!({ "problem": problem, "time": store::now_secs() }).to_string().as_bytes());
}

/// What went wrong the last time the certificate was fetched or loaded, if
/// anything did.
pub fn saved_problem() -> Option<String> {
    let value: Value = serde_json::from_slice(&std::fs::read(status_path()).ok()?).ok()?;
    value["problem"].as_str().map(str::to_string)
}

// ── turning it on and off (administrator commands and the app) ──────────────

/// Gets a certificate now and turns it on. If that fails, it stays off.
pub fn turn_on() -> Result<Info> {
    let name = tailnet_name()?;
    let info = fetch_and_store(&name)?;
    store::write_atomic(&marker(), b"on\n")?;
    set_problem(None);
    audit::record(
        Event::Changed,
        &format!("HTTPS for browsers over Tailscale turned on, with a certificate for {} valid for {} more days", info.name, info.days_left(store::now_secs())),
    );
    Ok(info)
}

/// Turns it off and deletes the certificate and its key. `false` if it was
/// not on.
pub fn turn_off() -> Result<bool> {
    let was_on = match std::fs::remove_file(marker()) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).context("could not turn it off"),
    };
    let had_cert = cert_path().exists();
    for path in [cert_path(), key_path(), status_path()] {
        let _ = std::fs::remove_file(path);
    }
    if was_on || had_cert {
        audit::record(Event::Changed, "HTTPS for browsers over Tailscale turned off; its certificate was deleted");
    }
    Ok(was_on)
}

/// For the app's This PC page (in `status.json`).
pub fn public_status(port: u16) -> Value {
    let on = wanted();
    let info = if on { stored() } else { None };
    json!({
        "available": installed(),
        "on": on,
        "address": info.as_ref().map(|i| i.address(port)),
        "expires": info.as_ref().map(|i| i.expires),
        "problem": if on { saved_problem() } else { None },
    })
}

// ── in the serving process ──────────────────────────────────────────────────

/// Gets a new certificate if one is due. `Some` if it did.
fn renew_if_due() -> Result<Option<Info>> {
    let name = tailnet_name()?;
    if !needs_new(stored().as_ref(), &name, store::now_secs()) {
        return Ok(None);
    }
    fetch_and_store(&name).map(Some)
}

/// Keeps the certificate served in step with the setting and renewed, for as
/// long as the host runs.
pub async fn keep_current() {
    // The certificate file as it was when last loaded, to notice a new one.
    let mut loaded: Option<Vec<u8>> = None;
    let mut next_check = Instant::now();
    let mut last_problem: Option<String> = None;
    loop {
        if !wanted() {
            if loaded.take().is_some() {
                tls::set_named(None);
            }
            next_check = Instant::now();
        } else {
            // Serve what is in hand first: asking Tailscale can take a while.
            let current = std::fs::read(cert_path()).ok();
            if current.is_none() && loaded.take().is_some() {
                tls::set_named(None);
            }
            if current.is_some() && current != loaded {
                // If it can't be loaded (maybe caught between the key and the
                // certificate being replaced), it is tried again shortly.
                if let Ok(Ok((_, named))) = tokio::task::spawn_blocking(load).await {
                    tls::set_named(Some(named));
                    loaded = current;
                }
            }
            if Instant::now() >= next_check {
                let checked = tokio::time::timeout(Duration::from_secs(300), tokio::task::spawn_blocking(renew_if_due)).await;
                let problem = match checked {
                    Ok(Ok(Ok(renewed))) => {
                        if let Some(info) = renewed {
                            audit::record(Event::Changed, &format!("the Tailscale HTTPS certificate for {} was renewed", info.name));
                        }
                        None
                    }
                    Ok(Ok(Err(e))) => Some(format!("{e:#}")),
                    Ok(Err(_)) => Some("the check stopped unexpectedly".to_string()),
                    Err(_) => Some("Tailscale took more than 5 minutes to answer".to_string()),
                };
                // Only a check that is still on counts (it may have been
                // turned off while Tailscale was being asked).
                if wanted() {
                    if let Some(why) = &problem {
                        // Once per new problem, not every hour.
                        if last_problem.as_ref() != Some(why) {
                            let left = stored().map(|i| format!("; the certificate in hand has {} days left", i.days_left(store::now_secs()))).unwrap_or_default();
                            audit::record(Event::CertificateFailed, &format!("could not renew the Tailscale HTTPS certificate: {why}{left}"));
                        }
                    }
                    set_problem(problem.as_deref());
                }
                next_check = Instant::now() + if problem.is_some() { RETRY_AFTER } else { CHECK_EVERY };
                last_problem = problem;
            }
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86400;

    #[test]
    fn only_the_tailscale_in_program_files_is_run() {
        // None where it isn't installed; never a bare name to search for.
        if let Some(exe) = tailscale() {
            assert!(exe.is_absolute());
            assert!(exe.to_string_lossy().ends_with(r"\Program Files\Tailscale\tailscale.exe"), "{}", exe.display());
        }
    }

    #[test]
    fn renews_only_when_missing_renamed_or_within_30_days() {
        let now = 1_800_000_000;
        let info = |name: &str, days: u64| Info { name: name.into(), expires: now + days * DAY };
        let name = "pc.example.ts.net";
        assert!(needs_new(None, name, now));
        assert!(!needs_new(Some(&info(name, 89)), name, now));
        assert!(!needs_new(Some(&info(name, 31)), name, now));
        assert!(needs_new(Some(&info(name, 30)), name, now));
        assert!(needs_new(Some(&info(name, 5)), name, now));
        assert!(needs_new(Some(&Info { name: name.into(), expires: now - DAY }), name, now)); // already expired
        assert!(!needs_new(Some(&info("PC.example.ts.net", 60)), name, now));
        assert!(needs_new(Some(&info("old-name.example.ts.net", 60)), name, now));
    }

    #[test]
    fn the_name_comes_from_tailscale_status() {
        let status = |dns: &str, domains: Value| json!({ "Self": { "DNSName": dns }, "CertDomains": domains });
        let ok = name_from_status(&status("pc.example.ts.net.", json!(["pc.example.ts.net"]))).unwrap();
        assert_eq!(ok, "pc.example.ts.net");
        assert_eq!(name_from_status(&status("PC.example.ts.net", json!(["pc.example.ts.net."]))).unwrap(), "pc.example.ts.net");
        // HTTPS not turned on for the tailnet.
        let off = name_from_status(&status("pc.example.ts.net.", Value::Null)).unwrap_err().to_string();
        assert!(off.contains("turned off for this tailnet"), "{off}");
        assert!(name_from_status(&status("pc.example.ts.net.", json!([]))).is_err());
        // Not signed in to Tailscale.
        assert!(name_from_status(&status("", json!(["pc.example.ts.net"]))).is_err());
        assert!(name_from_status(&json!({})).is_err());
        // A name the tailnet won't certify.
        assert!(name_from_status(&status("pc.example.ts.net.", json!(["other.example.ts.net"]))).is_err());
    }

    fn pem(label: &str, der: &[u8]) -> String {
        use base64::Engine;
        let text = base64::engine::general_purpose::STANDARD.encode(der);
        let lines: Vec<&str> = text.as_bytes().chunks(64).map(|l| std::str::from_utf8(l).unwrap()).collect();
        format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", lines.join("\n"))
    }

    /// A certificate for `name` ending `days` from now, and its key, as PEM.
    fn made(name: &str, days: u64) -> (String, String) {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
        params.not_after = (std::time::SystemTime::now() + Duration::from_secs(days * DAY)).into();
        let cert = params.self_signed(&key).unwrap();
        (pem("CERTIFICATE", cert.der()), pem("PRIVATE KEY", &key.serialize_der()))
    }

    #[test]
    fn reads_the_name_and_end_date_of_a_certificate() {
        let (cert, _) = made("pc.example.ts.net", 90);
        let info = info_of(cert.as_bytes()).unwrap();
        assert_eq!(info.name, "pc.example.ts.net");
        let days = info.days_left(store::now_secs());
        assert!((88..=90).contains(&days), "{days}");
        assert_eq!(info.address(8080), "https://pc.example.ts.net:8080/");
        assert!(info_of(b"not a certificate").is_err());
    }

    #[test]
    fn tailscale_output_splits_into_chain_and_key_that_match() {
        let (leaf, key) = made("pc.example.ts.net", 90);
        let (other, _) = made("issuer.example", 900);
        // `tailscale cert --cert-file - --key-file -` prints the chain, then the key.
        let printed = format!("{leaf}{other}{key}");
        let (certs, found_key) = split_pem(&printed);
        assert_eq!(CertificateDer::pem_slice_iter(certs.as_bytes()).count(), 2);
        assert!(found_key.starts_with("-----BEGIN PRIVATE KEY-----"));
        assert!(!certs.contains("PRIVATE KEY"));
        let (info, (name, _)) = ready(certs.as_bytes(), found_key.as_bytes()).unwrap();
        assert_eq!((info.name.as_str(), name.as_str()), ("pc.example.ts.net", "pc.example.ts.net"));
        // A key that belongs to another certificate is refused.
        let (_, wrong_key) = made("pc.example.ts.net", 90);
        assert!(ready(certs.as_bytes(), wrong_key.as_bytes()).is_err());
    }
}
