//! Command-line management of pairing and devices:
//!
//! ```text
//! owndesk pair [--unattended] [--view-only] [--minutes N] [--port P] [--address IP]
//! owndesk devices
//! owndesk revoke <device>
//! owndesk set <device> control=on|off unattended=on|off clipboard=on|off files=on|off browse=on|off
//! owndesk rendezvous [set <address> <key> | off]
//! owndesk discovery [on | off]
//! ```
//!
//! In an administrator terminal these manage the service (machine-wide data);
//! otherwise they manage a host running as you.

use anyhow::{Result, bail};

use crate::audit::{self, Event};
use crate::{discovery, rendezvous, store, tls};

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
    Ok(())
}

pub fn run(args: &[String]) -> Result<()> {
    let command = args.first().map(String::as_str).unwrap_or("");
    let rest = &args[1..];
    match command {
        "pair" => pair(rest),
        "devices" => list(),
        "revoke" => revoke(rest),
        "set" => set(rest),
        "rendezvous" => rendezvous_command(rest),
        "discovery" => discovery_command(rest),
        _ => bail!("unknown command {command}"),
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

/// `owndesk rendezvous`: shows, sets or removes the rendezvous server.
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

fn capital(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_urls_carry_everything_in_the_fragment() {
        let url = pairing_url("192.168.1.5", 8080, "CODE", "FP", &["100.1.2.3".into()]);
        assert!(url.starts_with("https://192.168.1.5:8080/#pair=CODE&fp=FP&host="));
        assert!(url.ends_with("&alt=100.1.2.3"));
        assert!(pairing_url("fd7a::1", 8080, "C", "F", &[]).starts_with("https://[fd7a::1]:8080/#"));
    }
}
