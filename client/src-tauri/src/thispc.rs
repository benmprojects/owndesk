//! "This PC": the Windows host, turned on and managed from the app.
//!
//! The installer puts the host program beside the app as `owndesk-host.exe`.
//! What the page shows comes from the Windows service manager and from the
//! status file the running host keeps (readable without special rights). What
//! it changes goes through `owndesk-host.exe app-do`, started elevated: Windows
//! asks the person to approve, the host program connects back to a localhost
//! port this app opened, takes one request and answers it. Any program on the
//! PC can connect to a localhost port, so the app answers only the connection
//! that Windows says belongs to the program it just started. Nothing secret
//! goes on that program's command line, which other programs can read. See
//! `src/appctl.rs` in the host.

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
        let published = status_file();
        // The company lock, though, is shown whatever the service is doing:
        // a locked PC whose service has stopped needs the admin PIN to bring
        // it back, so the page must still offer the way in.
        let lock = published.as_ref().and_then(|h| h.get("lock")).filter(|l| l["locked"] == true).cloned();
        let host = if service == "running" { published } else { None };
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
            "lock": lock,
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

    let host = elevate(&program, &format!("app-do {port}"))?;

    // The person has up to two minutes to answer the Windows prompt.
    let deadline = Instant::now() + Duration::from_secs(120);
    let stream = loop {
        match listener.accept() {
            Ok((stream, peer)) if peer.ip().is_loopback() && connection_owner(peer.port(), port) == Some(host) => break stream,
            // Something else on this PC: hang up and keep waiting for the host.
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
    let mut stream = stream;
    writeln!(stream, "{request}").map_err(|e| fail(0, e))?;
    reader.read_line(&mut line).map_err(|e| fail(0, format!("the host did not answer: {e}")))?;
    let reply: Value = serde_json::from_str(&line).map_err(|_| fail(0, "the host did not answer"))?;
    if reply["ok"] == true { Ok(reply) } else { Err(fail(0, reply["error"].as_str().unwrap_or("the host refused"))) }
}

/// Starts `program` with administrator rights; Windows shows its approval
/// prompt. Returns the new program's process id.
fn elevate(program: &std::path::Path, arguments: &str) -> Result<u32, String> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
    use windows::Win32::System::Threading::GetProcessId;
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{HSTRING, PCWSTR, w};
    let (file, parameters) = (HSTRING::from(program.as_os_str()), HSTRING::from(arguments));
    let mut start = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    if let Err(e) = unsafe { ShellExecuteExW(&mut start) } {
        // The prompt was answered No (or closed).
        return Err(if e.code() == ERROR_CANCELLED.to_hresult() {
            fail(0, "Administrator approval was not given, so nothing was changed.")
        } else {
            fail(0, format!("Windows could not start the host program ({e})."))
        });
    }
    if start.hProcess.is_invalid() {
        return Err(fail(0, "Windows did not say which program it started, so nothing was changed."));
    }
    let id = unsafe { GetProcessId(start.hProcess) };
    let _ = unsafe { CloseHandle(start.hProcess) };
    if id == 0 { Err(fail(0, "Windows did not say which program it started, so nothing was changed.")) } else { Ok(id) }
}

/// The process that owns the far end of a localhost connection to `my_port`
/// (the end that came from `peer_port`), as Windows records it.
fn connection_owner(peer_port: u16, my_port: u16) -> Option<u32> {
    use windows::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS};
    const IPV4: u32 = 2; // AF_INET
    const LOCALHOST: u32 = u32::from_le_bytes([127, 0, 0, 1]);
    let port = |raw: u32| u16::from_be(raw as u16);
    unsafe {
        let mut bytes = 0u32;
        GetExtendedTcpTable(None, &mut bytes, false, IPV4, TCP_TABLE_OWNER_PID_CONNECTIONS, 0);
        // Room to spare, in case connections were made in between; u32s keep it aligned.
        let mut table = vec![0u32; bytes as usize / 4 + 1024];
        let mut bytes = (table.len() * 4) as u32;
        if GetExtendedTcpTable(Some(table.as_mut_ptr() as *mut _), &mut bytes, false, IPV4, TCP_TABLE_OWNER_PID_CONNECTIONS, 0) != 0 {
            return None;
        }
        let head = &*(table.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
        let rows: &[MIB_TCPROW_OWNER_PID] = std::slice::from_raw_parts(head.table.as_ptr(), head.dwNumEntries as usize);
        rows.iter()
            .find(|row| row.dwLocalAddr == LOCALHOST && port(row.dwLocalPort) == peer_port && port(row.dwRemotePort) == my_port)
            .map(|row| row.dwOwningPid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_localhost_connection_is_traced_to_the_process_that_made_it() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let _mine = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (_stream, peer) = listener.accept().unwrap();
        assert_eq!(connection_owner(peer.port(), port), Some(std::process::id()));
        // A port nothing connected from belongs to nobody.
        assert_eq!(connection_owner(peer.port(), port.wrapping_add(1)), None);
    }
}
