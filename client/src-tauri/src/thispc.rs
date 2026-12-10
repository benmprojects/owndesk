//! "This PC": the Windows host, turned on and managed from the app.
//!
//! The installer puts the host program beside the app as `owndesk-host.exe`.
//! What the page shows comes from the Windows service manager and from the
//! status file the running host keeps (readable without special rights). What
//! it changes goes through `owndesk-host.exe app-do`, started elevated: Windows
//! asks the person to approve, the host program connects back to a localhost
//! port this app opened, proves it is the one just started (a one-time token),
//! takes one request and answers it. See `src/appctl.rs` in the host.

use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{fail, store};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The host program the installer put beside the app.
fn payload() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?.parent()?.join("owndesk-host.exe");
    path.exists().then_some(path)
}

/// "running", "stopped" or "absent", from the service manager.
fn service_state() -> &'static str {
    let Ok(output) = std::process::Command::new("sc").args(["query", "owndesk"]).creation_flags(CREATE_NO_WINDOW).output() else {
        return "absent";
    };
    let text = String::from_utf8_lossy(&output.stdout);
    // "STATE : 4 RUNNING": the number is the same in every language.
    let state = text.lines().find_map(|line| {
        let (label, value) = line.split_once(':')?;
        label.trim().eq_ignore_ascii_case("STATE").then(|| value.trim().chars().next()).flatten()
    });
    match state {
        Some('4') => "running",
        Some(_) => "stopped",
        None => "absent",
    }
}

fn status_file() -> Option<Value> {
    let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
    let bytes = std::fs::read(PathBuf::from(base).join("owndesk-public").join("status.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// What the page shows. Needs no approval.
#[tauri::command]
pub async fn pc_status() -> Value {
    tauri::async_runtime::spawn_blocking(|| {
        let service = service_state();
        // The file outlives the service; it only describes a running host.
        let host = if service == "running" { status_file() } else { None };
        let current = host.as_ref().and_then(|h| h["rendezvous"]["url"].as_str()).map(str::to_string);
        // Servers this app knows from the hosts it is paired with, as one-tap choices.
        let mut offers: Vec<Value> = Vec::new();
        for known in store::load_hosts() {
            let Some(server) = known.rendezvous else { continue };
            if current.as_deref() == Some(server.url.as_str()) || offers.iter().any(|o| o["url"] == server.url.as_str()) {
                continue;
            }
            offers.push(json!({ "host": known.id, "name": known.name, "url": server.url }));
        }
        json!({
            "included": payload().is_some(),
            "service": service,
            "name": std::env::var("COMPUTERNAME").unwrap_or_else(|_| "This PC".into()),
            "host": host,
            "offers": offers,
            "app_version": env!("CARGO_PKG_VERSION"),
        })
    })
    .await
    .unwrap_or_else(|_| json!({ "included": false, "service": "absent" }))
}

/// One change to the host, with administrator approval. `request` is what
/// `appctl::handle` takes: `{"do": "on"}`, `{"do": "pair", …}`, and so on.
/// `{"do": "rendezvous-use", "host": <id>}` copies a paired host's server.
#[tauri::command]
pub async fn pc_do(mut request: Value) -> Result<Value, String> {
    if request["do"] == "rendezvous-use" {
        let from = store::find_host(request["host"].as_str().unwrap_or_default()).map_err(crate::err0)?;
        let server = from.rendezvous.ok_or_else(|| fail(0, "That PC has no rendezvous server."))?;
        request = json!({ "do": "rendezvous", "url": server.url, "key": server.key().map_err(crate::err0)? });
    }
    let wants_code = request["do"] == "pair";
    let mut reply = tauri::async_runtime::spawn_blocking(move || ask_host(&request)).await.map_err(|e| fail(0, e))??;
    if wants_code {
        // The QR code is drawn here; the host only hands back the link.
        let url = reply["url"].as_str().unwrap_or_default().to_string();
        let svg = qrcode::QrCode::new(url.as_bytes())
            .map_err(|e| fail(0, e))?
            .render::<qrcode::render::svg::Color>()
            .min_dimensions(260, 260)
            .quiet_zone(true)
            .dark_color(qrcode::render::svg::Color("#111"))
            .light_color(qrcode::render::svg::Color("#fff"))
            .build();
        reply["svg"] = json!(svg);
    }
    Ok(reply)
}

/// Starts the host program elevated and exchanges one request and reply.
fn ask_host(request: &Value) -> Result<Value, String> {
    let program = payload().ok_or_else(|| fail(0, "This copy of OwnDesk doesn't include the host. Install OwnDesk from the installer."))?;
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| fail(0, e))?;
    let port = listener.local_addr().map_err(|e| fail(0, e))?.port();
    listener.set_nonblocking(true).map_err(|e| fail(0, e))?;
    let token = store::b64(&ring::rand::generate::<[u8; 24]>(&ring::rand::SystemRandom::new()).map_err(|_| fail(0, "no random numbers"))?.expose());

    elevate(&program, &format!("app-do {port} {token}"))?;

    // The person has up to two minutes to answer the Windows prompt.
    let deadline = Instant::now() + Duration::from_secs(120);
    let stream = loop {
        match listener.accept() {
            Ok((stream, peer)) if peer.ip().is_loopback() => break stream,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() > deadline {
                    return Err(fail(0, "The host did not start. Try again."));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(fail(0, e)),
        }
    };
    stream.set_nonblocking(false).map_err(|e| fail(0, e))?;
    stream.set_read_timeout(Some(Duration::from_secs(90))).map_err(|e| fail(0, e))?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| fail(0, e))?);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| fail(0, e))?;
    if line.trim() != token {
        return Err(fail(0, "Something else answered instead of the host."));
    }
    let mut stream = stream;
    writeln!(stream, "{request}").map_err(|e| fail(0, e))?;
    line.clear();
    reader.read_line(&mut line).map_err(|e| fail(0, format!("the host did not answer: {e}")))?;
    let reply: Value = serde_json::from_str(&line).map_err(|_| fail(0, "the host did not answer"))?;
    if reply["ok"] == true { Ok(reply) } else { Err(fail(0, reply["error"].as_str().unwrap_or("the host refused"))) }
}

/// Starts `program` with administrator rights; Windows shows its approval prompt.
fn elevate(program: &std::path::Path, arguments: &str) -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{HSTRING, w};
    let started = unsafe { ShellExecuteW(None, w!("runas"), &HSTRING::from(program.as_os_str()), &HSTRING::from(arguments), None, SW_HIDE) };
    // Above 32 means it started; otherwise the value is an error code.
    match started.0 as usize {
        n if n > 32 => Ok(()),
        // 5: the prompt was answered No (or closed).
        5 => Err(fail(0, "Administrator approval was not given, so nothing was changed.")),
        n => Err(fail(0, format!("Windows could not start the host program (code {n})."))),
    }
}
