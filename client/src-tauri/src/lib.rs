//! owndesk for Windows: a machine list of paired PCs, pairing by QR code or
//! link, and the shared viewer page. All traffic to a host goes through the
//! commands here, over HTTPS pinned to the host's certificate fingerprint; the
//! page itself never talks to a host except for the WebRTC media.

#[cfg(desktop)]
mod appwindow;
/// The Windows clipboard, shared with the host.
#[cfg(windows)]
#[path = "../../../src/clipwin.rs"]
mod clipwin;
#[cfg(target_os = "android")]
mod keystore;
mod link;
mod net;
mod phonehost;
mod store;
mod transfer;
mod update;

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use store::{Host, Identity};

/// Session tokens, by host id, with the address that worked. Memory only.
static SESSIONS: Mutex<Option<HashMap<String, (String, String)>>> = Mutex::new(None);

fn session(host: &str) -> Option<(String, String)> {
    SESSIONS.lock().unwrap().as_ref()?.get(host).cloned()
}

fn set_session(host: &str, token: Option<(String, String)>) {
    let mut guard = SESSIONS.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    match token {
        Some(t) => {
            map.insert(host.to_string(), t);
        }
        None => {
            map.remove(host);
        }
    }
}

/// Errors reach the page as "<status> <message>" so it can tell a refused
/// sign-in (401) from a network failure (0).
fn fail(status: u16, message: impl std::fmt::Display) -> String {
    format!("{status} {message}")
}

fn err0(e: anyhow::Error) -> String {
    // rustls wraps the pinning failure as "unexpected error: …".
    fail(0, format!("{e:#}").replace("unexpected error: ", ""))
}

/// Addresses to try for a host: the one that worked last, then the rest.
fn addresses(host: &Host) -> Vec<String> {
    let mut list: Vec<String> = host.last_address.iter().cloned().collect();
    list.extend(host.addresses.iter().filter(|a| Some(*a) != host.last_address.as_ref()).cloned());
    list
}

#[derive(Serialize)]
struct HostView {
    id: String,
    name: String,
    addresses: Vec<String>,
    port: u16,
    device_name: String,
    perms: store::Perms,
    last_connected: Option<u64>,
}

impl From<Host> for HostView {
    fn from(h: Host) -> Self {
        HostView {
            id: h.id,
            name: h.name,
            addresses: h.addresses,
            port: h.port,
            device_name: h.device_name,
            perms: h.perms,
            last_connected: h.last_connected,
        }
    }
}

#[tauri::command]
fn list_hosts() -> Vec<HostView> {
    let mut hosts = store::load_hosts();
    hosts.sort_by(|a, b| b.last_connected.cmp(&a.last_connected).then(a.name.cmp(&b.name)));
    hosts.into_iter().map(HostView::from).collect()
}

/// Whether a host is reachable, and at which address. Every address is tried
/// at once; the first that proves it is the right PC wins.
#[tauri::command]
async fn probe(host_id: String) -> Result<Value, String> {
    let host = store::find_host(&host_id).map_err(err0)?;
    let mut tries = tokio::task::JoinSet::new();
    for address in addresses(&host) {
        let (fingerprint, port) = (host.id.clone(), host.port);
        tries.spawn(async move {
            let reply = net::request(&address, port, &fingerprint, "GET", "/api/hello", None, None, Duration::from_secs(4)).await;
            let hello = reply.ok().filter(|r| r.status == 200).map(|r| serde_json::from_slice::<Value>(&r.body).unwrap_or_default());
            (address, hello)
        });
    }
    while let Some(Ok((address, hello))) = tries.join_next().await {
        if let Some(hello) = hello {
            // "android" for a phone host; older hosts don't say (a PC).
            let os = hello["os"].as_str().unwrap_or("windows").to_string();
            return Ok(json!({ "online": true, "address": address, "os": os }));
        }
    }
    Ok(json!({ "online": false }))
}

/// Android: colours the status and navigation bars to match the page (light
/// or dark). Elsewhere the window frame follows the system by itself.
#[tauri::command]
fn system_bars(dark: bool) {
    #[cfg(target_os = "android")]
    let _ = keystore::system_bars(dark);
    #[cfg(not(target_os = "android"))]
    let _ = dark;
}

#[tauri::command]
fn device_name() -> String {
    store::device_name()
}

#[tauri::command]
fn device_id() -> Result<String, String> {
    Identity::load().map(|i| i.device_id()).map_err(err0)
}

/// Pairs with the host in a pairing link (scanned, pasted or read from an image).
#[tauri::command]
async fn pair(link: String, device_name: String) -> Result<HostView, String> {
    let link = store::parse_link(&link).map_err(err0)?;
    let identity = Identity::load().map_err(err0)?;
    let device_name: String = device_name.chars().filter(|c| !c.is_control()).take(48).collect::<String>().trim().to_string();
    let device_name = if device_name.is_empty() { store::device_name() } else { device_name };
    let body = json!({ "code": link.code, "name": device_name, "public_key": store::b64(&identity.public_key()) });
    // Report every address's failure, not just the last one's.
    let mut errors: Vec<String> = Vec::new();
    for address in &link.addresses {
        match net::request(address, link.port, &link.fingerprint, "POST", "/api/pair", None, Some(&body), Duration::from_secs(10)).await {
            Ok(reply) if reply.status == 200 => {
                let data = reply.json().map_err(err0)?;
                let perms: store::Perms = serde_json::from_value(data["perms"].clone()).unwrap_or_default();
                let host = Host {
                    id: link.fingerprint.clone(),
                    name: data["host"].as_str().unwrap_or(&link.host).to_string(),
                    addresses: link.addresses.clone(),
                    port: link.port,
                    device_name: device_name.clone(),
                    perms,
                    paired: store::now_secs(),
                    last_connected: None,
                    last_address: Some(address.clone()),
                };
                let mut hosts = store::load_hosts();
                hosts.retain(|h| h.id != host.id);
                hosts.push(host.clone());
                store::save_hosts(&hosts).map_err(err0)?;
                let _ = store::set_device_name(&device_name);
                return Ok(host.into());
            }
            // The host answered and said no: trying another address won't help.
            Ok(reply) => return Err(fail(reply.status, reply.text())),
            Err(e) => errors.push(format!("{address}: {e:#}").replace("unexpected error: ", "")),
        }
    }
    Err(fail(0, if errors.is_empty() { "no address to try".to_string() } else { errors.join("; ") }))
}

/// Signs in to a host: answers its challenge with this device's key. If the
/// host asks the person at the PC first, this waits for their answer.
async fn sign_in_to(host: &Host) -> Result<Value, String> {
    let identity = Identity::load().map_err(err0)?;
    let mut last_error = fail(0, format!("{} is not reachable", host.name));
    for address in addresses(host) {
        let challenge = match net::request(&address, host.port, &host.id, "GET", "/api/challenge", None, None, Duration::from_secs(6)).await {
            Ok(reply) if reply.status == 200 => reply.json().map_err(err0)?,
            Ok(reply) => return Err(fail(reply.status, reply.text())),
            Err(e) => {
                last_error = fail(0, format!("{address}: {e:#}"));
                continue;
            }
        };
        let nonce = challenge["nonce"].as_str().unwrap_or_default();
        let message = format!("owndesk-auth-v1\n{nonce}\n{}\n{}", host.id, identity.device_id());
        let body = json!({ "device_id": identity.device_id(), "nonce": nonce, "signature": store::b64(&identity.sign(message.as_bytes())) });
        // Allow for the 30-second consent prompt.
        let reply = net::request(&address, host.port, &host.id, "POST", "/api/auth", None, Some(&body), Duration::from_secs(45))
            .await
            .map_err(err0)?;
        if reply.status != 200 {
            return Err(fail(reply.status, reply.text()));
        }
        let data = reply.json().map_err(err0)?;
        let token = data["token"].as_str().unwrap_or_default().to_string();
        set_session(&host.id, Some((token, address.clone())));
        let perms: store::Perms = serde_json::from_value(data["perms"].clone()).unwrap_or_default();
        let _ = store::update_host(&host.id, |h| {
            h.last_address = Some(address.clone());
            h.last_connected = Some(store::now_secs());
            h.perms = perms;
        });
        return Ok(json!({ "name": data["name"], "perms": data["perms"], "host": host.name }));
    }
    Err(last_error)
}

#[tauri::command]
async fn sign_in(host_id: String) -> Result<Value, String> {
    let host = store::find_host(&host_id).map_err(err0)?;
    sign_in_to(&host).await
}

/// An API call for the viewer page, signed in. Signs in again once if the
/// session lapsed.
#[tauri::command]
async fn host_request(host_id: String, method: String, path: String, body: Option<Value>) -> Result<Value, String> {
    if !path.starts_with("/api/") || !matches!(method.as_str(), "GET" | "POST") {
        return Err(fail(400, "not an OwnDesk API call"));
    }
    let host = store::find_host(&host_id).map_err(err0)?;
    for attempt in 0..2 {
        if session(&host.id).is_none() {
            sign_in_to(&host).await?;
        }
        let (token, address) = session(&host.id).ok_or_else(|| fail(401, "not signed in"))?;
        let reply = net::request(&address, host.port, &host.id, &method, &path, Some(&token), body.as_ref(), Duration::from_secs(25))
            .await
            .map_err(err0)?;
        match reply.status {
            200 => return reply.json().map_err(err0),
            401 if attempt == 0 => set_session(&host.id, None),
            status => return Err(fail(status, reply.text())),
        }
    }
    Err(fail(401, "the PC would not accept this device"))
}

#[tauri::command]
fn rename_host(host_id: String, name: String) -> Result<(), String> {
    let name: String = name.chars().filter(|c| !c.is_control()).take(48).collect();
    store::update_host(&host_id, |h| h.name = name.trim().to_string()).map_err(err0)
}

#[tauri::command]
fn forget_host(host_id: String) -> Result<(), String> {
    set_session(&host_id, None);
    let mut hosts = store::load_hosts();
    hosts.retain(|h| h.id != host_id);
    store::save_hosts(&hosts).map_err(err0)
}

/// Looks for a QR code in a greyscale picture (webcam frame or image file).
/// The page sends the pixels as the raw request body, width in a header.
#[tauri::command]
fn decode_qr(request: tauri::ipc::Request<'_>) -> Result<Option<String>, String> {
    let tauri::ipc::InvokeBody::Raw(pixels) = request.body() else {
        return Err(fail(400, "expected raw pixels"));
    };
    let width: usize = request
        .headers()
        .get("x-width")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| fail(400, "missing width"))?;
    if width == 0 || pixels.len() % width != 0 {
        return Err(fail(400, "bad picture size"));
    }
    let height = pixels.len() / width;
    let mut image = rqrr::PreparedImage::prepare_from_greyscale(width, height, |x, y| pixels[y * width + x]);
    for grid in image.detect_grids() {
        if let Ok((_, text)) = grid.decode() {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init());
    #[cfg(target_os = "android")]
    let builder = builder.plugin(keystore::plugin()).plugin(tauri_plugin_clipboard_manager::init());
    #[cfg(mobile)]
    let builder = builder.plugin(tauri_plugin_barcode_scanner::init()).setup(|app| {
        use tauri::Manager;
        // On a phone, keep data in the app's private folder.
        if let Ok(dir) = app.path().app_data_dir() {
            store::init_dir(dir);
        }
        // The phone host comes back on if it was on.
        phonehost::start_if_enabled();
        Ok(())
    });
    // Desktop only: each remote app in a window of its own.
    #[cfg(desktop)]
    let builder = builder.invoke_handler(tauri::generate_handler![
        list_hosts,
        probe,
        device_name,
        device_id,
        system_bars,
        pair,
        sign_in,
        host_request,
        rename_host,
        forget_host,
        decode_qr,
        appwindow::open_app_window,
        appwindow::fit_app_window,
        appwindow::set_app_title,
        appwindow::close_app_window,
        transfer::clip_watch,
        transfer::clip_unwatch,
        transfer::clip_send,
        transfer::send_files,
        transfer::get_files,
        transfer::show_in_folder,
        link::link_probe,
        link::save_link_report,
        link::link_reports,
        phonehost::server::phone_host_status,
        phonehost::server::phone_host_start,
        phonehost::server::phone_host_stop,
        phonehost::server::phone_host_pair,
        phonehost::server::phone_host_devices,
        phonehost::server::phone_host_revoke,
        phonehost::server::phone_host_set,
        phonehost::server::phone_host_rename,
        phonehost::server::phone_host_log,
        phonehost::server::phone_battery_status,
        phonehost::server::phone_battery_ask,
        phonehost::server::phone_state,
        phonehost::server::phone_open_settings,
        phonehost::server::phone_ask_sound,
        update::update_version,
        update::update_check,
        update::update_install
    ]);
    #[cfg(mobile)]
    let builder = builder.invoke_handler(tauri::generate_handler![
        list_hosts,
        probe,
        device_name,
        device_id,
        system_bars,
        pair,
        sign_in,
        host_request,
        rename_host,
        forget_host,
        decode_qr,
        transfer::clip_watch,
        transfer::clip_unwatch,
        transfer::clip_send,
        transfer::send_files,
        transfer::get_files,
        link::link_probe,
        link::save_link_report,
        link::link_reports,
        phonehost::server::phone_host_status,
        phonehost::server::phone_host_start,
        phonehost::server::phone_host_stop,
        phonehost::server::phone_host_pair,
        phonehost::server::phone_host_devices,
        phonehost::server::phone_host_revoke,
        phonehost::server::phone_host_set,
        phonehost::server::phone_host_rename,
        phonehost::server::phone_host_log,
        phonehost::server::phone_battery_status,
        phonehost::server::phone_battery_ask,
        phonehost::server::phone_state,
        phonehost::server::phone_open_settings,
        phonehost::server::phone_ask_sound,
        update::update_version,
        update::update_check,
        update::update_install
    ]);
    builder
        .run(tauri::generate_context!())
        .expect("error while running OwnDesk");
}
