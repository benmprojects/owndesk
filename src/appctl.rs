//! Being turned on, off and managed from the OwnDesk app's "This PC" page.
//!
//! The app's installer puts a copy of this program beside the app as
//! `owndesk-host.exe`. That copy never runs as the service: Windows can't
//! replace a program that is running, and an installer that can't replace
//! its files asks for a reboot. Instead:
//!
//!   * **Turning on** (`app-do`, run by the app with administrator approval)
//!     copies it to `owndesk.exe` in the same folder, installs the service
//!     from that copy, and leaves a marker in the data folder saying the app
//!     looks after this host.
//!   * **Updates:** when the app is updated, the installer replaces
//!     `owndesk-host.exe`. The service notices within half a minute, swaps
//!     its own program for the new one and restarts itself (`Upkeep`).
//!   * **Removal:** if the app is uninstalled, the service removes itself.
//!
//! Everything that changes the host (pairing codes, devices, permissions, the
//! rendezvous server) needs administrator rights, as on the command line. The
//! app starts `owndesk-host.exe app-do <port>` elevated (Windows asks the
//! person to approve), and the two talk over a localhost connection the app
//! opened: the request goes one way and the result (a pairing link, say)
//! comes back, without either being written anywhere other users could read.
//! Nothing secret is on the command line; the app knows it is talking to the
//! program it started by that program's process id.
//!
//! What the page *shows* needs no approval: the service's helper keeps a small
//! status file (`%ProgramData%\owndesk-public\status.json`, read-only to
//! ordinary users) with the version, addresses, paired devices' names and
//! permissions, and the rendezvous server's address and state. No keys.

use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::audit::{self, Event};
use crate::{admin, lock, rendezvous, service, store};

/// The copy the app's installer owns.
pub const PAYLOAD: &str = "owndesk-host.exe";
/// The copy the service runs.
const SERVICE_EXE: &str = "owndesk.exe";
/// The service's previous program, for the moment between swap and restart.
const OLD_EXE: &str = "owndesk.old.exe";
/// The app itself; if it and the payload are gone, the app was uninstalled.
const APP_EXE: &str = "owndesk-client.exe";

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;

fn marker() -> PathBuf {
    store::data_dir().join("managed-by-app")
}

/// Whether the app looks after this host (turned on from "This PC").
pub fn managed() -> bool {
    marker().exists()
}

fn here() -> Result<PathBuf> {
    let me = std::env::current_exe()?;
    me.parent().map(Path::to_path_buf).ok_or_else(|| anyhow!("no folder for {}", me.display()))
}

// ── requests from the app ───────────────────────────────────────────────────

/// `owndesk app-do <port>`: connects back to the app, takes one
/// request and answers it.
pub fn run(args: &[String]) -> Result<()> {
    let Some(port) = args.get(1).and_then(|p| p.parse::<u16>().ok()) else { bail!("app-do is run by the OwnDesk app") };
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).context("the app is not waiting for this")?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut line = String::new();
    BufReader::new(stream.try_clone()?).read_line(&mut line)?;
    let reply = match serde_json::from_str::<Value>(&line).map_err(anyhow::Error::from).and_then(|request| handle(&request)) {
        Ok(mut reply) => {
            reply["ok"] = json!(true);
            reply
        }
        Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
    };
    writeln!(stream, "{reply}")?;
    Ok(())
}

fn handle(request: &Value) -> Result<Value> {
    // OWNDESK_DATA (a host run by hand for testing) needs no elevation.
    if !store::is_elevated() && std::env::var_os("OWNDESK_DATA").is_none() {
        bail!("This needs administrator approval.");
    }
    let flag = |name: &str, default: bool| request[name].as_bool().unwrap_or(default);
    let text = |name: &str| request[name].as_str().unwrap_or_default().to_string();
    let action = request["do"].as_str().unwrap_or_default();
    // The company lock (see lock.rs): while this PC is locked, every change
    // needs the admin PIN first, which opens the settings for a few minutes.
    // The lock's own requests check the PIN themselves. Turning the host on
    // stays allowed only to bring back a service that has gone missing.
    let exempt = matches!(action, "lock-set" | "lock-open" | "lock-shut" | "lock-remove") || (action == "on" && !service::exists());
    if !exempt {
        lock::guard().map_err(|e| anyhow!(e))?;
    }
    match action {
        "lock-set" => {
            if !service::exists() {
                bail!("Turn this PC's host on first, then lock it: a locked PC keeps its host running for IT.");
            }
            let devices: Vec<String> = request["devices"]
                .as_array()
                .map(|list| list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            // A PC has no list of PCs it may connect to; that is the app's own.
            lock::set(&text("pin"), &devices, &[]).map_err(|e| anyhow!(e))?;
            Ok(publish_lock_now())
        }
        "lock-open" => {
            lock::unlock_for_a_while(&text("pin")).map_err(|e| anyhow!(e))?;
            Ok(publish_lock_now())
        }
        "lock-shut" => {
            lock::shut();
            Ok(publish_lock_now())
        }
        "lock-remove" => {
            lock::remove(&text("pin")).map_err(|e| anyhow!(e))?;
            Ok(publish_lock_now())
        }
        "on" => {
            turn_on()?;
            Ok(json!({}))
        }
        "off" => {
            turn_off()?;
            Ok(json!({}))
        }
        "pair" => {
            let perms = store::Perms {
                control: flag("control", true),
                clipboard: flag("clipboard", true),
                files: flag("files", true),
                unattended: flag("unattended", false),
                browse: flag("browse", false),
            };
            let minutes = request["minutes"].as_u64().unwrap_or(10).clamp(1, 60);
            let code = store::new_pairing(perms, minutes)?;
            let (url, _) = admin::pairing_link(&code, service::HELPER_PORT, None)?;
            audit::record(Event::Changed, &format!("made a pairing code for {minutes} min with {}", perms.describe()));
            Ok(json!({ "url": url, "expires": store::now_secs() + minutes * 60, "perms": perms }))
        }
        "revoke" => {
            let device = store::update_devices(|devices| {
                let device = store::lookup(devices, &text("device"))?.clone();
                devices.retain(|d| d.id != device.id);
                Ok(device)
            })?;
            audit::record(Event::Revoked, &format!("removed \"{}\" ({})", device.name, device.id));
            Ok(json!({}))
        }
        "set" => {
            let summary = store::update_devices(|devices| {
                let device = store::lookup(devices, &text("device"))?;
                device.perms = store::Perms {
                    control: flag("control", device.perms.control),
                    clipboard: flag("clipboard", device.perms.clipboard),
                    files: flag("files", device.perms.files),
                    unattended: flag("unattended", device.perms.unattended),
                    browse: flag("browse", device.perms.browse),
                };
                Ok(format!("\"{}\" ({}) now allowed: {}", device.name, device.id, device.perms.describe()))
            })?;
            audit::record(Event::Changed, &summary);
            Ok(json!({}))
        }
        "rendezvous" => {
            let server = rendezvous::save(&text("url"), &text("key"))?;
            audit::record(Event::Changed, &format!("rendezvous server set to {}", server.url));
            Ok(json!({ "url": server.url }))
        }
        "discovery" => {
            let on = flag("on", true);
            crate::discovery::set_visible(on)?;
            audit::record(Event::Changed, if on { "this PC now answers devices searching the network" } else { "this PC no longer answers devices searching the network" });
            Ok(json!({}))
        }
        "rendezvous-off" => {
            rendezvous::clear()?;
            audit::record(Event::Changed, "rendezvous server removed");
            Ok(json!({}))
        }
        "tailscale-cert" => {
            if flag("on", true) {
                let info = crate::tailcert::turn_on()?;
                Ok(json!({ "address": info.address(service::HELPER_PORT) }))
            } else {
                crate::tailcert::turn_off()?;
                Ok(json!({}))
            }
        }
        other => bail!("unknown request \"{other}\""),
    }
}

/// Installs (or repairs) the service from this program and marks it as looked
/// after by the app. Paired devices and the host's identity are kept.
fn turn_on() -> Result<()> {
    let me = std::env::current_exe()?;
    let target = here()?.join(SERVICE_EXE);
    if service::exists() {
        service::uninstall().context("could not stop the service that was already there")?;
    }
    if me != target {
        // The old service's helpers take a moment to let go of the file.
        let mut copied = std::fs::copy(&me, &target);
        for _ in 0..40 {
            if copied.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
            copied = std::fs::copy(&me, &target);
        }
        copied.with_context(|| format!("could not put the host in place at {}", target.display()))?;
    }
    let installed = std::process::Command::new(&target)
        .arg("install-service")
        .env("OWNDESK_QUIET", "1")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("could not start the installer step")?;
    if !installed.status.success() {
        let said = format!("{}{}", String::from_utf8_lossy(&installed.stdout), String::from_utf8_lossy(&installed.stderr));
        bail!("the service could not be installed: {}", said.lines().last().unwrap_or("no reason given").trim());
    }
    store::write_atomic(&marker(), b"The OwnDesk app keeps this host up to date and removes it with the app.\n")?;
    audit::record(Event::Changed, "this PC was turned on as a host from the OwnDesk app");
    Ok(())
}

/// Stops and removes the service. Paired devices and the identity stay in the
/// data folder, so turning it on again needs no new pairing.
fn turn_off() -> Result<()> {
    if service::exists() {
        service::uninstall()?;
    }
    let _ = std::fs::remove_file(marker());
    let me = std::env::current_exe()?;
    let target = here()?.join(SERVICE_EXE);
    if me != target {
        for _ in 0..20 {
            if std::fs::remove_file(&target).is_ok() || !target.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    audit::record(Event::Changed, "this PC was turned off as a host from the OwnDesk app");
    Ok(())
}

// ── the service keeping itself current ──────────────────────────────────────

pub enum Outcome {
    Nothing,
    /// The new program is in place and a restart has been asked for.
    Restarting,
    /// The app is gone and so, now, is the service.
    Removed,
}

/// How many times the service tries to switch to a new host version (30 s
/// apart) before leaving it until the app's copy changes again.
const SWAP_ATTEMPTS: u32 = 5;

/// Run from the service loop: follows the app's copy of the host program.
pub struct Upkeep {
    next: Instant,
    own: Option<[u8; 32]>,
    /// The payload as last looked at: size, time, and whether it had settled.
    seen: Option<(u64, Option<SystemTime>)>,
    /// A payload that was swapped in already, and how many times that was
    /// tried (so a failed restart isn't retried for ever).
    tried: Option<([u8; 32], u32)>,
    missing_since: Option<Instant>,
    /// The app is gone but the PC is company-locked, and that has been logged.
    kept_while_locked: bool,
}

impl Upkeep {
    pub fn new() -> Upkeep {
        Upkeep {
            next: Instant::now() + Duration::from_secs(20),
            own: None,
            seen: None,
            tried: None,
            missing_since: None,
            kept_while_locked: false,
        }
    }

    pub fn tick(&mut self, log: &dyn Fn(&str)) -> Outcome {
        if Instant::now() < self.next {
            return Outcome::Nothing;
        }
        self.next = Instant::now() + Duration::from_secs(30);
        if !managed() {
            return Outcome::Nothing;
        }
        let (Ok(me), Ok(dir)) = (std::env::current_exe(), here()) else { return Outcome::Nothing };
        let _ = std::fs::remove_file(dir.join(OLD_EXE));
        let payload = dir.join(PAYLOAD);

        let Ok(meta) = std::fs::metadata(&payload) else {
            // During an update the installer removes the old files for a few
            // seconds. Only a lasting absence, of the app too, means uninstalled.
            if dir.join(APP_EXE).exists() {
                self.missing_since = None;
                return Outcome::Nothing;
            }
            let since = *self.missing_since.get_or_insert_with(Instant::now);
            if since.elapsed() < Duration::from_secs(120) {
                return Outcome::Nothing;
            }
            if lock::locked() {
                // A company-locked PC keeps its host for IT even without the
                // app. Reinstalling the app (and removing the lock there with
                // the admin PIN) is how it is taken off for good.
                if !self.kept_while_locked {
                    self.kept_while_locked = true;
                    log("the OwnDesk app was uninstalled, but this PC is company-locked: the host keeps running");
                    audit::record(Event::Changed, "the OwnDesk app was uninstalled while this PC is company-locked; the host service keeps running for IT");
                }
                return Outcome::Nothing;
            }
            log("the OwnDesk app has been uninstalled; removing the host service too");
            return match remove_self(&me, &dir) {
                Ok(()) => Outcome::Removed,
                Err(e) => {
                    log(&format!("could not remove the service: {e:#}"));
                    self.missing_since = Some(Instant::now());
                    Outcome::Nothing
                }
            };
        };
        self.missing_since = None;
        self.kept_while_locked = false;

        // Wait until the file has stopped changing (the installer may still be writing it).
        let stamp = (meta.len(), meta.modified().ok());
        if self.seen != Some(stamp) {
            self.seen = Some(stamp);
            self.next = Instant::now() + Duration::from_secs(5);
            return Outcome::Nothing;
        }
        let Ok(theirs) = std::fs::read(&payload).map(|bytes| store::sha256(&bytes)) else { return Outcome::Nothing };
        if self.own.is_none() {
            self.own = std::fs::read(&me).ok().map(|bytes| store::sha256(&bytes));
        }
        if self.own == Some(theirs) {
            return Outcome::Nothing;
        }
        // A virus scanner looking at a freshly written program holds it for a
        // moment, and moving it aside then fails: try again on the next
        // round, a few times.
        let attempts = match self.tried {
            Some((tried, attempts)) if tried == theirs => attempts,
            _ => 0,
        };
        if attempts >= SWAP_ATTEMPTS {
            return Outcome::Nothing;
        }
        self.tried = Some((theirs, attempts + 1));

        log("the app has a different host version; switching to it");
        match swap_and_restart(&me, &dir, &payload) {
            Ok(()) => Outcome::Restarting,
            Err(e) => {
                let left = SWAP_ATTEMPTS - attempts - 1;
                log(&format!("could not switch to the app's host version: {e:#} ({left} more tries)"));
                Outcome::Nothing
            }
        }
    }
}

/// A running program can't be overwritten but can be renamed: move this one
/// aside, put the new one in its place, and have the service restarted.
fn swap_and_restart(me: &Path, dir: &Path, payload: &Path) -> Result<()> {
    let old = dir.join(OLD_EXE);
    let _ = std::fs::remove_file(&old);
    std::fs::rename(me, &old).context("could not move the running program aside")?;
    if let Err(e) = std::fs::copy(payload, me) {
        let _ = std::fs::rename(&old, me);
        return Err(e).context("could not copy the new program into place");
    }
    // A company-locked service refuses to be stopped; its own update restart
    // is the exception.
    crate::service::allow_stop_for_restart();
    std::process::Command::new("cmd")
        .args(["/c", "net stop owndesk & net start owndesk"])
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .context("could not ask for the service to be restarted")?;
    Ok(())
}

/// The app was uninstalled: delete the service, its firewall rule and (once
/// this process has ended) its program.
fn remove_self(me: &Path, dir: &Path) -> Result<()> {
    service::delete()?;
    let _ = std::fs::remove_file(marker());
    let tidy = format!(
        "ping -n 6 127.0.0.1 >nul & del /q \"{}\" \"{}\" & rmdir \"{}\"",
        me.display(),
        dir.join(OLD_EXE).display(),
        dir.display()
    );
    let _ = std::process::Command::new("cmd").args(["/c", &tidy]).creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS).spawn();
    audit::record(Event::Changed, "the OwnDesk app was uninstalled; the host service removed itself");
    Ok(())
}

// ── status for the app ──────────────────────────────────────────────────────

/// After a change to the company lock: the lock's state, also written straight
/// into the published status (the service rewrites the rest every few
/// seconds), so the This PC page doesn't show the old state in between.
fn publish_lock_now() -> Value {
    let lock = lock::status();
    let path = public_dir().join("status.json");
    if let Some(mut status) = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) {
        status["lock"] = lock.clone();
        let _ = store::write_atomic(&path, status.to_string().as_bytes());
    }
    lock
}

pub(crate) fn public_dir() -> PathBuf {
    let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
    PathBuf::from(base).join("owndesk-public")
}

/// Keeps `status.json` current, for the app's "This PC" page. Run by the
/// service's helper for as long as it lives.
pub async fn publish_status(fingerprint: String, port: u16) {
    let dir = public_dir();
    // Ordinary users may read it; only the system and administrators own or
    // write it. Without that, nothing is published: writing into a folder
    // somebody else controls would let them point the file anywhere.
    if let Err(e) = crate::folder::guard_public(&dir) {
        audit::record(Event::Changed, &format!("the status folder {} could not be made safe, so the app's This PC page will show less: {e:#}", dir.display()));
        return;
    }
    let path = dir.join("status.json");
    let mut written = String::new();
    let mut tailscale: Option<String> = None;
    let mut asked: Option<Instant> = None;
    loop {
        // Asking Tailscale starts a program; once a minute is plenty.
        if asked.is_none_or(|at| at.elapsed() > Duration::from_secs(60)) {
            tailscale = tokio::task::spawn_blocking(crate::tailscale_address).await.ok().flatten();
            asked = Some(Instant::now());
        }
        let addresses: Vec<String> = crate::lan_address().into_iter().chain(tailscale.clone()).collect();
        let devices: Vec<Value> = store::load_devices()
            .into_iter()
            .map(|d| json!({ "id": d.id, "name": d.name, "perms": d.perms, "paired": d.paired, "last_seen": d.last_seen }))
            .collect();
        let status = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "port": port,
            "fingerprint": fingerprint,
            "addresses": addresses,
            "devices": devices,
            "rendezvous": { "url": rendezvous::load().map(|s| s.url), "status": rendezvous::status() },
            "discovery": { "visible": crate::discovery::visible(), "listening": crate::discovery::listening(), "port": crate::discovery::PORT },
            "tailscale_https": crate::tailcert::public_status(port),
            "managed": managed(),
            // The company lock, for the This PC page (no PIN or hash here).
            "lock": lock::status(),
        })
        .to_string();
        if status != written && store::write_atomic(&path, status.as_bytes()).is_ok() {
            written = status;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}
