//! Command-line management of pairing and devices:
//!
//! ```text
//! owndesk pair [--unattended] [--view-only] [--minutes N] [--port P] [--address IP]
//! owndesk devices
//! owndesk revoke <device>
//! owndesk set <device> control=on|off unattended=on|off clipboard=on|off files=on|off browse=on|off
//! owndesk rendezvous [set <address> <key> | off]
//! owndesk discovery [on | off]
//! owndesk status
//! owndesk tailscale-cert [on | off | status]
//! ```
//!
//! In an administrator terminal these manage the service (machine-wide data);
//! otherwise they manage a host running as you.

use anyhow::{Result, bail};

use crate::audit::{self, Event};
use crate::{discovery, rendezvous, service, store, tailcert, tls};

fn scope() -> &'static str {
    if store::machine_wide() {
        "the OwnDesk service on this PC (machine-wide)"
    } else {
        "OwnDesk running as you on this PC (not the service; use an administrator terminal for that)"
    }
}

/// The URL a pairing QR code holds. The browser viewer opens it directly; the
/// apps read the code, fingerprint and other addresses from the fragment.
pub fn pairing_url(address: &str, port: u16, code: &str, fingerprint: &str, others: &[String]) -> String {
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "host".into());
    let address = if address.contains(':') { format!("[{address}]") } else { address.to_string() };
    let mut url = format!("https://{address}:{port}/#pair={code}&fp={fingerprint}&host={host}");
    if !others.is_empty() {
        url.push_str(&format!("&alt={}", others.join(",")));
    }
    url
}

/// The QR code as text for a terminal (light modules on dark, which phone
/// cameras read fine, inverted so it shows on a dark console).
pub fn qr_text(data: &str) -> String {
    use qrcode::render::unicode::Dense1x2;
    match qrcode::QrCode::new(data.as_bytes()) {
        Ok(code) => code.render::<Dense1x2>().dark_color(Dense1x2::Light).light_color(Dense1x2::Dark).quiet_zone(true).build(),
        Err(e) => format!("(could not draw a QR code: {e})"),
    }
}

/// The pairing link for `code`, and the addresses it names.
pub fn pairing_link(code: &str, port: u16, address: Option<String>) -> Result<(String, Vec<String>)> {
    let fingerprint = tls::fingerprint()?;
    let lan = crate::lan_address();
    let tailscale = crate::tailscale_address();
    let mut addresses: Vec<String> = address.into_iter().chain(lan).chain(tailscale).collect();
    addresses.dedup();
    let Some(first) = addresses.first().cloned() else { bail!("this PC has no network address to pair over") };
    // With a rendezvous server set, the device can also pair and connect from
    // another network.
    let url = pairing_url(&first, port, code, &fingerprint, &addresses[1..]) + &rendezvous::link_part();
    Ok((url, addresses))
}

/// Prints a pairing QR code and the details beside it.
pub fn print_pairing(code: &str, perms: store::Perms, minutes: u64, port: u16, address: Option<String>) -> Result<()> {
    let (url, addresses) = pairing_link(code, port, address)?;
    println!("{}", qr_text(&url));
    println!("  Scan with the OwnDesk app, or the phone's camera to pair in the browser.");
    println!("  Pairing code (single use, {minutes} minutes): {code}");
    println!("  The device will be allowed: {}", perms.describe());
    println!("  Addresses: {}", addresses.iter().map(|a| format!("{a}:{port}")).collect::<Vec<_>>().join(", "));
    if let Some(server) = rendezvous::load() {
        println!("  Away from this network: through {}", server.url);
    }
    println!("  Link: {url}");
    // A browser on the tailnet can pair at the Tailscale name instead, where
    // it checks a real certificate.
    if let Some(info) = tailcert::stored().filter(|_| tailcert::wanted()) {
        println!("  Link for a browser over Tailscale: {}", pairing_url(&info.name, port, code, &tls::fingerprint()?, &[]));
    }
    Ok(())
}

pub fn run(args: &[String]) -> Result<()> {
    let command = args.first().map(String::as_str).unwrap_or("");
    let rest = &args[1..];
    // The company lock (lock.rs): the command line follows the same lock as
    // the app. While this PC is locked, a change needs the settings opened
    // with the admin PIN first; the opening is shared, so open it in the app
    // and the command line may change things for those few minutes too.
    if changes_settings(command, rest.first().map(String::as_str)) && !crate::lock::open() {
        bail!(
            "This PC is locked by your IT team, so its host settings can't be changed here. \
             Unlock them in the OwnDesk app (This PC > Company lock) with the admin PIN, \
             then run this again within 5 minutes."
        );
    }
    match command {
        "pair" => pair(rest),
        "devices" => list(),
        "revoke" => revoke(rest),
        "set" => set(rest),
        "rendezvous" => rendezvous_command(rest),
        "discovery" => discovery_command(rest),
        "status" => status(),
        "tailscale-cert" => tailscale_cert_command(rest),
        _ => bail!("unknown command {command}"),
    }
}

/// Whether `owndesk <command> <word> …` changes the host's settings (and so
/// follows the company lock), as opposed to only showing them.
fn changes_settings(command: &str, word: Option<&str>) -> bool {
    match command {
        "pair" | "revoke" | "set" => true,
        "rendezvous" => matches!(word, Some("set" | "off")),
        "discovery" | "tailscale-cert" => matches!(word, Some("on" | "off")),
        _ => false,
    }
}

fn pair(args: &[String]) -> Result<()> {
    let mut perms = store::Perms { control: true, clipboard: true, files: true, unattended: false, browse: false };
    let (mut minutes, mut port, mut address) = (10u64, 8080u16, None);
    let mut i = 0;
    while i < args.len() {
        let value = || args.get(i + 1).cloned().ok_or_else(|| anyhow::anyhow!("{} needs a value", args[i]));
        match args[i].as_str() {
            "--unattended" => perms.unattended = true,
            "--view-only" => perms.control = false,
            "--minutes" => {
                minutes = value()?.parse::<u64>()?.clamp(1, 60);
                i += 1;
            }
            "--port" => {
                port = value()?.parse()?;
                i += 1;
            }
            "--address" => {
                address = Some(value()?);
                i += 1;
            }
            other => bail!("unknown option {other} (expected --unattended, --view-only, --minutes, --port, --address)"),
        }
        i += 1;
    }
    let code = store::new_pairing(perms, minutes)?;
    println!("Pairing a new device with {}.", scope());
    println!();
    print_pairing(&code, perms, minutes, port, address)
}

fn ago(secs: u64) -> String {
    let d = store::now_secs().saturating_sub(secs);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86399 => format!("{} h ago", d / 3600),
        _ => format!("{} days ago", d / 86400),
    }
}

fn list() -> Result<()> {
    let devices = store::load_devices();
    println!("Devices paired with {}:", scope());
    if devices.is_empty() {
        println!("  none yet. Run `owndesk pair` to add one.");
        return Ok(());
    }
    for d in devices {
        println!();
        println!("  {}  {}", d.id, d.name);
        println!("    allowed:   {}", d.perms.describe());
        println!("    paired:    {}", ago(d.paired));
        let seen = d.last_seen.map(ago).unwrap_or_else(|| "never".into());
        println!("    last seen: {seen}{}", d.last_ip.map(|ip| format!(" from {ip}")).unwrap_or_default());
    }
    Ok(())
}

fn revoke(args: &[String]) -> Result<()> {
    let Some(what) = args.first() else { bail!("usage: owndesk revoke <device id or name>") };
    let device = store::update_devices(|devices| {
        let device = store::lookup(devices, what)?.clone();
        devices.retain(|d| d.id != device.id);
        Ok(device)
    })?;
    audit::record(Event::Revoked, &format!("removed \"{}\" ({})", device.name, device.id));
    println!("Removed \"{}\" ({}). If it is connected, its session ends within a few seconds.", device.name, device.id);
    Ok(())
}

fn set(args: &[String]) -> Result<()> {
    let Some(what) = args.first() else {
        bail!("usage: owndesk set <device> control=on|off unattended=on|off clipboard=on|off files=on|off browse=on|off")
    };
    if args.len() < 2 {
        bail!("say what to change, e.g. `owndesk set {what} unattended=on`");
    }
    let summary = store::update_devices(|devices| {
        let device = store::lookup(devices, what)?;
        for change in &args[1..] {
            let Some((field, value)) = change.split_once('=') else { bail!("expected field=on|off, got {change}") };
            let on = match value.to_ascii_lowercase().as_str() {
                "on" | "yes" | "true" => true,
                "off" | "no" | "false" => false,
                _ => bail!("{change}: use on or off"),
            };
            match field.to_ascii_lowercase().as_str() {
                "control" => device.perms.control = on,
                "unattended" => device.perms.unattended = on,
                "clipboard" => device.perms.clipboard = on,
                "files" => device.perms.files = on,
                "browse" => device.perms.browse = on,
                _ => bail!("unknown permission {field} (control, unattended, clipboard, files, browse)"),
            }
        }
        Ok(format!("\"{}\" ({}) now allowed: {}", device.name, device.id, device.perms.describe()))
    })?;
    audit::record(Event::Changed, &summary);
    println!("{summary}");
    Ok(())
}

/// `owndesk discovery`: shows, or turns on or off, answering devices that search the network.
fn discovery_command(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        None | Some("status") => {
            if discovery::visible() {
                println!("Devices searching this network find {}.", scope());
                println!("They see its name and that it runs OwnDesk; pairing still needs a code from this PC.");
                println!("To stop answering them: owndesk discovery off");
            } else {
                println!("Devices searching this network do not find {}.", scope());
                println!("Paired devices still connect at the addresses they know.");
                println!("To let devices find it: owndesk discovery on");
            }
            Ok(())
        }
        Some(word @ ("on" | "off")) => {
            let on = word == "on";
            discovery::set_visible(on)?;
            audit::record(Event::Changed, if on { "this PC now answers devices searching the network" } else { "this PC no longer answers devices searching the network" });
            if on {
                println!("{} now answers devices searching this network.", capital(scope()));
            } else {
                println!("{} no longer answers devices searching this network.", capital(scope()));
            }
            Ok(())
        }
        Some(other) => bail!("unknown option {other} (expected on or off)"),
    }
}

/// `owndesk tailscale-cert`: shows, or turns on or off, a certificate from
/// Tailscale that browsers trust (see `tailcert.rs`).
fn tailscale_cert_command(args: &[String]) -> Result<()> {
    let port = service::HELPER_PORT;
    match args.first().map(String::as_str) {
        None | Some("status") => {
            if !tailcert::wanted() {
                println!("HTTPS for browsers over Tailscale is off for {}.", scope());
                println!("A browser can still open this PC at its address, but warns about its certificate,");
                println!("and can't tell this PC from someone in the middle. The OwnDesk app is not affected.");
                println!();
                println!("To get a certificate browsers trust from Tailscale: owndesk tailscale-cert on");
                println!("Tailscale's certificates are listed publicly, so this makes the PC's Tailscale name");
                println!("(like pc-name.tailnet-name.ts.net) public. Nothing else about the PC.");
                return Ok(());
            }
            println!("HTTPS for browsers over Tailscale is on for {}.", scope());
            match tailcert::stored() {
                Some(info) => {
                    println!("  Open in a browser on the tailnet: {}", info.address(port));
                    println!("  Certificate: valid for {} more days; renewed when 30 are left.", info.days_left(store::now_secs()));
                }
                None => println!("  No certificate yet."),
            }
            if let Some(problem) = tailcert::saved_problem() {
                println!("  Last renewal attempt failed: {problem}");
            }
            println!("To stop: owndesk tailscale-cert off");
            Ok(())
        }
        Some("on") => {
            println!("Asking Tailscale for a certificate (this can take a minute).");
            let info = tailcert::turn_on()?;
            println!("{} now has a certificate browsers trust, for {}.", capital(scope()), info.name);
            println!("  Open in a browser on the tailnet: {}", info.address(port));
            println!("  It is valid for {} more days and renewed automatically.", info.days_left(store::now_secs()));
            println!("A browser paired at an IP address needs pairing again at this address (it is a");
            println!("different site to the browser). A running host picks this up within a few seconds.");
            Ok(())
        }
        Some("off") => {
            if tailcert::turn_off()? {
                println!("{} no longer offers browsers a Tailscale certificate; it has been deleted.", capital(scope()));
                println!("The name stays in the public certificate logs: they keep every certificate ever issued.");
            } else {
                println!("HTTPS for browsers over Tailscale was already off for {}.", scope());
            }
            Ok(())
        }
        Some(other) => bail!("unknown option {other} (expected on, off or status)"),
    }
}

fn rendezvous_command(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        None | Some("status") => {
            let Some(server) = rendezvous::load() else {
                println!("No rendezvous server is set for {}.", scope());
                println!("Devices reach this PC on the local network or over Tailscale only.");
                println!();
                println!("To use your own server (see the rendezvous folder's README):");
                println!("  owndesk rendezvous set https://<your-worker>.workers.dev <server key>");
                return Ok(());
            };
            println!("Rendezvous server for {}:", scope());
            println!("  {}", server.url);
            match rendezvous::saved_status() {
                Some((rendezvous::Status::Connected, since)) => println!("  Connected ({}).", ago(since)),
                Some((rendezvous::Status::Connecting, _)) => println!("  Connecting."),
                Some((rendezvous::Status::Problem(why), since)) => println!("  Not connected ({}): {why}", ago(since)),
                Some((rendezvous::Status::Off, _)) | None => println!("  Not connected yet (is OwnDesk running?)."),
            }
            Ok(())
        }
        Some("set") => {
            let (Some(url), Some(key)) = (args.get(1), args.get(2)) else {
                bail!("usage: owndesk rendezvous set https://<your-worker>.workers.dev <server key>")
            };
            let server = rendezvous::save(url, key)?;
            audit::record(Event::Changed, &format!("rendezvous server set to {}", server.url));
            println!("{} will now also be reachable through {}.", capital(scope()), server.url);
            println!("It connects within a few seconds; check with `owndesk rendezvous`.");
            println!("Paired devices pick this up the next time they connect on the local network");
            println!("or Tailscale. New pairing codes include it.");
            Ok(())
        }
        Some("off") => {
            rendezvous::clear()?;
            audit::record(Event::Changed, "rendezvous server removed");
            println!("{} no longer uses a rendezvous server.", capital(scope()));
            Ok(())
        }
        Some(other) => bail!("unknown option {other} (expected set <address> <key>, or off)"),
    }
}

/// `owndesk status`: one plain-text summary of the service, for a person or
/// a script. Needs no administrator rights: it reads the status the service
/// publishes for the app's This PC page.
fn status() -> Result<()> {
    println!("OwnDesk {} (this program)", env!("CARGO_PKG_VERSION"));
    if !crate::service::exists() {
        println!("Service: not installed. Nothing on this PC can be controlled from another device.");
        println!("  Turn it on from the OwnDesk app (This PC), or see the README.");
        return Ok(());
    }
    let path = crate::appctl::public_dir().join("status.json");
    let published = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    match (&published, age) {
        // The service rewrites the file every few seconds while it runs.
        (Some(_), Some(age)) if age.as_secs() < 30 => println!("Service: installed and running."),
        (Some(_), _) => println!("Service: installed, but not running (its last status is shown below)."),
        (None, _) => {
            println!("Service: installed, but it has not reported anything yet (is it starting?).");
            return Ok(());
        }
    }
    let Some(status) = published else { return Ok(()) };
    for line in describe_status(&status) {
        println!("{line}");
    }
    Ok(())
}

/// The lines `owndesk status` prints for the service's published status.
fn describe_status(status: &serde_json::Value) -> Vec<String> {
    let mut lines = Vec::new();
    let text = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
    if let Some(version) = status["version"].as_str() {
        lines.push(format!("  Version: {version}"));
    }
    if status["lock"]["locked"] == true {
        let devices = status["lock"]["devices"].as_array().map_or(0, Vec::len);
        let open = status["lock"]["openFor"].as_u64().map(|s| format!(", settings open for {}:{:02}", s / 60, s % 60)).unwrap_or_default();
        lines.push(format!("  Company lock: on, for {devices} IT device(s){open}. Changes need the admin PIN (OwnDesk app, This PC)."));
    }
    let port = status["port"].as_u64().unwrap_or(0);
    let addresses: Vec<String> = status["addresses"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|a| a.as_str())
                .map(|a| if a.contains(':') { format!("https://[{a}]:{port}/") } else { format!("https://{a}:{port}/") })
                .collect()
        })
        .unwrap_or_default();
    if addresses.is_empty() {
        lines.push("  Addresses: none (no local network or Tailscale address)".into());
    } else {
        lines.push(format!("  Open in a browser: {}", addresses.join("  ")));
    }
    let devices = status["devices"].as_array().cloned().unwrap_or_default();
    let unattended = devices.iter().filter(|d| d["perms"]["unattended"].as_bool() == Some(true)).count();
    lines.push(format!("  Paired devices: {} ({unattended} unattended)", devices.len()));
    for d in &devices {
        let seen = d["last_seen"].as_u64().map(ago).unwrap_or_else(|| "never".into());
        lines.push(format!("    {}  {}  (last seen {seen})", text(&d["id"]), text(&d["name"])));
    }
    match status["rendezvous"]["url"].as_str() {
        Some(url) => {
            let state = &status["rendezvous"]["status"];
            let how = match state["state"].as_str() {
                Some("connected") => "connected".to_string(),
                Some("connecting") => "connecting".to_string(),
                Some("problem") => format!("not connected: {}", text(&state["detail"])),
                _ => "not connected".to_string(),
            };
            lines.push(format!("  Away from home: through {url} ({how})"));
        }
        None => lines.push("  Away from home: no rendezvous server (local network and Tailscale only)".into()),
    }
    let found = status["discovery"]["visible"].as_bool() == Some(true);
    lines.push(format!("  Found by devices searching this network: {}", if found { "yes" } else { "no" }));
    if status["managed"].as_bool() == Some(true) {
        lines.push("  Kept up to date by the OwnDesk app on this PC.".into());
    }
    lines
}

fn capital(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The company lock gates every command that changes something, and only
    /// those: showing the settings stays open while locked.
    #[test]
    fn the_lock_gates_changes_and_only_changes() {
        for (command, word) in [
            ("pair", None),
            ("pair", Some("--unattended")),
            ("revoke", Some("abc")),
            ("set", Some("abc")),
            ("rendezvous", Some("set")),
            ("rendezvous", Some("off")),
            ("discovery", Some("on")),
            ("discovery", Some("off")),
            ("tailscale-cert", Some("on")),
            ("tailscale-cert", Some("off")),
        ] {
            assert!(changes_settings(command, word), "{command} {word:?} changes settings");
        }
        for (command, word) in [
            ("devices", None),
            ("status", None),
            ("rendezvous", None),
            ("rendezvous", Some("status")),
            ("discovery", None),
            ("discovery", Some("status")),
            ("tailscale-cert", None),
            ("tailscale-cert", Some("status")),
        ] {
            assert!(!changes_settings(command, word), "{command} {word:?} only shows");
        }
    }

    #[test]
    fn status_says_when_the_company_lock_is_on() {
        let off = describe_status(&serde_json::json!({ "version": "1.0.0", "lock": { "locked": false } }));
        assert!(!off.iter().any(|l| l.contains("Company lock")), "{off:?}");
        let on = describe_status(&serde_json::json!({
            "version": "1.0.0",
            "lock": { "locked": true, "devices": ["aa", "bb"], "openFor": 125 }
        }));
        let line = on.iter().find(|l| l.contains("Company lock")).expect("a lock line");
        assert!(line.contains("2 IT device(s)") && line.contains("open for 2:05"), "{line}");
    }

    #[test]
    fn status_says_what_the_service_published() {
        let status = serde_json::json!({
            "version": "9.9.9",
            "port": 8080,
            "addresses": ["192.0.2.10", "fd7a::1"],
            "devices": [
                { "id": "aa11", "name": "Phone", "perms": { "unattended": true }, "last_seen": null },
                { "id": "bb22", "name": "Laptop", "perms": { "unattended": false } }
            ],
            "rendezvous": { "url": "https://example.workers.dev", "status": { "state": "problem", "detail": "wrong key" } },
            "discovery": { "visible": false },
            "managed": true
        });
        let text = describe_status(&status).join("
");
        assert!(text.contains("Version: 9.9.9"));
        assert!(text.contains("https://192.0.2.10:8080/  https://[fd7a::1]:8080/"));
        assert!(text.contains("Paired devices: 2 (1 unattended)"));
        assert!(text.contains("aa11  Phone  (last seen never)"));
        assert!(text.contains("through https://example.workers.dev (not connected: wrong key)"));
        assert!(text.contains("searching this network: no"));
        assert!(text.contains("Kept up to date"));
        // Nothing set: says so plainly.
        let bare = describe_status(&serde_json::json!({ "port": 8080, "addresses": [], "devices": [] })).join("
");
        assert!(bare.contains("Addresses: none"));
        assert!(bare.contains("no rendezvous server"));
    }

    #[test]
    fn pairing_urls_carry_everything_in_the_fragment() {
        let url = pairing_url("192.168.1.5", 8080, "CODE", "FP", &["100.1.2.3".into()]);
        assert!(url.starts_with("https://192.168.1.5:8080/#pair=CODE&fp=FP&host="));
        assert!(url.ends_with("&alt=100.1.2.3"));
        assert!(pairing_url("fd7a::1", 8080, "C", "F", &[]).starts_with("https://[fd7a::1]:8080/#"));
    }
}
