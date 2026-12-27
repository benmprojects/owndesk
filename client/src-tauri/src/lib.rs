//! owndesk for Windows: a machine list of paired PCs, pairing by QR code or
//! link, and the shared viewer page. All traffic to a host goes through the
//! commands here, over HTTPS pinned to the host's certificate fingerprint; the
//! page itself never talks to a host except for the WebRTC media.
//!
//! A host is reached at one of its addresses (local network or Tailscale), or,
//! when none answers and the host has one, through its rendezvous server.

#[cfg(desktop)]
mod appwindow;
/// The Windows clipboard, shared with the host.
#[cfg(windows)]
#[path = "../../../src/clipwin.rs"]
mod clipwin;
mod filemgr;
mod finder;
#[cfg(target_os = "android")]
mod keystore;
mod link;
/// A video connection made by the app, where the web view has none.
#[cfg(desktop)]
mod nativertc;
mod net;
mod phonehost;
mod store;
/// The terminal viewer (`owndesk-term`).
#[cfg(desktop)]
pub mod term;
/// The Windows host, managed from the app ("This PC").
#[cfg(windows)]
mod thispc;
/// Other desktops have no Windows host to manage.
#[cfg(all(desktop, not(windows)))]
#[path = "thispc_none.rs"]
mod thispc;
mod transfer;
mod update;
/// Waking a sleeping PC.
mod wake;
/// The wake-up packet, shared with the PC host.
#[path = "../../../src/wol.rs"]
mod wol;

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use store::{Host, Identity};

/// Session tokens, by host id, with the address that worked. Memory only.
static SESSIONS: Mutex<Option<HashMap<String, (String, String)>>> = Mutex::new(None);

fn session(host: &str) -> Option<(String, String)> {
    SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(host).cloned()
}

fn set_session(host: &str, token: Option<(String, String)>) {
    let mut guard = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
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

/// Addresses to try for a host: the one that worked last, then the rest, and
/// last of all its rendezvous server (for when this device is on another
/// network).
fn addresses(host: &Host) -> Vec<String> {
    let mut list: Vec<String> = host.last_address.iter().filter(|a| a.as_str() != net::RENDEZVOUS).cloned().collect();
    list.extend(host.addresses.iter().filter(|a| Some(*a) != host.last_address.as_ref()).cloned());
    // Its own server, or one it was found on (see `server_online`).
    if net::server_for(&host.id).is_some() {
        list.push(net::RENDEZVOUS.to_string());
    }
    list
}

/// How long the addresses a host is saved with get before the local network
/// is searched for it as well.
const SEARCH_AFTER: Duration = Duration::from_millis(300);

/// The address to use: whichever answers "are you there" first. A direct
/// address is preferred, so the rendezvous server wins only if no direct one
/// has answered a moment after it did. On failure, why each one failed.
async fn best_address(host: &Host) -> Result<String, String> {
    let mut tries = tokio::task::JoinSet::new();
    for address in addresses(host) {
        let (fingerprint, port) = (host.id.clone(), host.port);
        tries.spawn(async move {
            let reply = net::request(&address, port, &fingerprint, "GET", "/api/hello", None, None, Duration::from_secs(12)).await;
            let outcome = match reply {
                Ok(r) if r.status == 200 => Ok(()),
                Ok(r) => Err(format!("answered {}", r.status)),
                Err(e) => Err(format!("{e:#}").replace("unexpected error: ", "")),
            };
            (address, outcome)
        });
    }
    // Its address may have changed: after a moment for the known ones,
    // search the local network for it too.
    let saved = host.clone();
    tries.spawn(async move {
        tokio::time::sleep(SEARCH_AFTER).await;
        match finder::refind(&saved, true).await {
            Some((address, _)) => (address, Ok(())),
            None => ("this network".to_string(), Err("it did not answer a search".to_string())),
        }
    });
    let mut through_server = None;
    let mut errors: Vec<String> = Vec::new();
    let grace = tokio::time::sleep(Duration::from_secs(3600));
    tokio::pin!(grace);
    loop {
        tokio::select! {
            joined = tries.join_next() => match joined {
                None => break,
                Some(Ok((address, Ok(())))) if address != net::RENDEZVOUS => return Ok(address),
                Some(Ok((address, Ok(())))) => {
                    through_server = Some(address);
                    grace.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(1200));
                }
                Some(Ok((address, Err(why)))) => errors.push(format!("{address}: {why}")),
                Some(Err(_)) => {}
            },
            _ = &mut grace => break,
        }
    }
    through_server.ok_or_else(|| if errors.is_empty() { "no address to try".to_string() } else { errors.join("; ") })
}

/// One GET to a host's rendezvous server (an ordinary HTTPS site).
fn server_get(fingerprint: &str, path: &str) -> anyhow::Result<Value> {
    let (url, key) = net::server_for(fingerprint).ok_or_else(|| anyhow::anyhow!("no rendezvous server is known for it"))?;
    server_get_at(&url, &key, path)
}

fn server_get_at(url: &str, key: &str, path: &str) -> anyhow::Result<Value> {
    let reply = ureq::get(&format!("{url}{path}"))
        .set("authorization", &format!("Bearer {key}"))
        .timeout(Duration::from_secs(6))
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(401, _) => anyhow::anyhow!("the rendezvous server did not accept the server key"),
            ureq::Error::Status(code, _) => anyhow::anyhow!("the rendezvous server answered {code}"),
            e => anyhow::anyhow!("could not reach the rendezvous server: {e}"),
        })?;
    Ok(serde_json::from_str(&reply.into_string()?)?)
}

/// The rendezvous servers this device knows from the hosts it is paired with
/// (address and key), each once.
fn known_servers() -> Vec<(String, String)> {
    let mut servers: Vec<(String, String)> = Vec::new();
    for saved in store::load_hosts().into_iter().filter_map(|h| h.rendezvous) {
        if servers.iter().all(|(url, _)| *url != saved.url) {
            if let Ok(key) = saved.key() {
                servers.push((saved.url, key));
            }
        }
    }
    servers
}

/// Whether a host is connected to a rendezvous server this device can use.
/// Asked at most once a minute per host: the machine list refreshes far more
/// often than that.
///
/// A host normally tells its paired devices which server it uses, but only
/// when they connect to it directly. If this device has not been told (the
/// host turned its server on while one of them was away), the servers known
/// from the other hosts are asked: someone's devices usually share one. A
/// host found that way is reached like any other, with the certificate it
/// was paired with still the only one accepted.
async fn server_online(fingerprint: &str) -> bool {
    static SEEN: Mutex<Option<HashMap<String, (std::time::Instant, bool)>>> = Mutex::new(None);
    if let Some((when, online)) = SEEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(fingerprint)).copied() {
        if when.elapsed() < Duration::from_secs(60) {
            return online;
        }
    }
    let id = fingerprint.to_string();
    let online = tauri::async_runtime::spawn_blocking(move || {
        let (own, servers) = match net::server_for(&id) {
            Some(server) => (true, vec![server]),
            None => (false, known_servers()),
        };
        for (url, key) in servers {
            let there = server_get_at(&url, &key, &format!("/v1/status/{id}")).is_ok_and(|reply| reply["online"] == true);
            if there {
                if !own {
                    net::remember_server(&id, &url, &key);
                }
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(fingerprint.to_string(), (std::time::Instant::now(), online));
    online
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
    /// The host's rendezvous server (its address only, never the key).
    rendezvous: Option<String>,
    /// Whether the host has said how to wake it from sleep.
    wakeable: bool,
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
            rendezvous: h.rendezvous.map(|r| r.url),
            wakeable: !h.wake.is_empty(),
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
/// at once; the first that proves it is the right PC wins. If none answers
/// (this device is on another network), the host's rendezvous server is asked
/// whether the host is connected to it.
#[tauri::command]
async fn probe(host_id: String) -> Result<Value, String> {
    let host = store::find_host(&host_id).map_err(err0)?;
    let mut tries = tokio::task::JoinSet::new();
    for address in addresses(&host).into_iter().filter(|a| a != net::RENDEZVOUS) {
        let (fingerprint, port) = (host.id.clone(), host.port);
        tries.spawn(async move {
            let reply = net::request(&address, port, &fingerprint, "GET", "/api/hello", None, None, Duration::from_secs(4)).await;
            let hello = reply.ok().filter(|r| r.status == 200).map(|r| serde_json::from_slice::<Value>(&r.body).unwrap_or_default());
            (address, hello)
        });
    }
    // Its address may have changed: search the local network for it too.
    let saved = host.clone();
    tries.spawn(async move {
        tokio::time::sleep(SEARCH_AFTER).await;
        match finder::refind(&saved, false).await {
            Some((address, hello)) => (address, Some(hello)),
            None => (String::new(), None),
        }
    });
    while let Some(Ok((address, hello))) = tries.join_next().await {
        if let Some(hello) = hello {
            // "android" for a phone host; older hosts don't say (a PC).
            let os = hello["os"].as_str().unwrap_or("windows").to_string();
            if host.os.as_deref() != Some(os.as_str()) {
                let _ = store::update_host(&host.id, |h| h.os = Some(os.clone()));
            }
            return Ok(json!({ "online": true, "address": address, "os": os }));
        }
    }
    if server_online(&host.id).await {
        let os = host.os.unwrap_or_else(|| "windows".into());
        return Ok(json!({ "online": true, "address": net::RENDEZVOUS, "os": os, "away": true }));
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
    phonehost::lock::guard()?;
    let link = store::parse_link(&link).map_err(err0)?;
    let identity = Identity::load().map_err(err0)?;
    let device_name: String = device_name.chars().filter(|c| !c.is_control()).take(48).collect::<String>().trim().to_string();
    let device_name = if device_name.is_empty() { store::device_name() } else { device_name };
    let body = json!({ "code": link.code, "name": device_name, "public_key": store::b64(&identity.public_key()) });
    // A host with a rendezvous server can be paired from another network.
    let from_link = link.rendezvous.as_ref().and_then(|(url, key)| store::Rendezvous::new(url, key).ok());
    let mut routes = link.addresses.clone();
    if let Some(server) = &from_link {
        net::remember_server(&link.fingerprint, &server.url, &server.key().map_err(err0)?);
        routes.push(net::RENDEZVOUS.to_string());
    }
    // Report every address's failure, not just the last one's.
    let mut errors: Vec<String> = Vec::new();
    for address in &routes {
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
                    last_address: (address != net::RENDEZVOUS).then(|| address.clone()),
                    // The host's own word on its server wins over the link's.
                    rendezvous: data.get("rendezvous").and_then(store::Rendezvous::from_reply).or(from_link),
                    os: None,
                    wake: Vec::new(),
                };
                let paired = host.clone();
                store::change_hosts(|hosts| {
                    hosts.retain(|h| h.id != paired.id);
                    hosts.push(paired);
                })
                .map_err(err0)?;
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
    // Why each address failed, if none works.
    let mut errors: Vec<String> = Vec::new();
    // If the host has not told this device about a server, see whether one
    // this device already knows has it (see `server_online`).
    if net::server_for(&host.id).is_none() {
        server_online(&host.id).await;
    }
    // Start with the address that answers now; with several addresses and the
    // host away, trying them one after another would take a long time.
    let mut order = addresses(host);
    if !order.is_empty() {
        let best = best_address(host).await.map_err(|why| fail(0, format!("{} is not reachable ({why})", host.name)))?;
        order.retain(|a| a != &best);
        order.insert(0, best);
    }
    for address in order {
        let challenge = match net::request(&address, host.port, &host.id, "GET", "/api/challenge", None, None, Duration::from_secs(6)).await {
            Ok(reply) if reply.status == 200 => reply.json().map_err(err0)?,
            Ok(reply) => return Err(fail(reply.status, reply.text())),
            Err(e) => {
                errors.push(format!("{address}: {e:#}").replace("unexpected error: ", ""));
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
        let away = address == net::RENDEZVOUS;
        let _ = store::update_host(&host.id, |h| {
            if !away {
                h.last_address = Some(address.clone());
            }
            h.last_connected = Some(store::now_secs());
            h.perms = perms;
            // A host that knows about rendezvous servers says whether it has
            // one (null if not); an older host says nothing, and nothing changes.
            if let Some(server) = data.get("rendezvous") {
                h.rendezvous = store::Rendezvous::from_reply(server);
            }
            // How to wake it from sleep: kept for when it is asleep. Said by
            // every host that can be woken; one that says nothing keeps what
            // it said before.
            if let Some(said) = data.get("wake").and_then(Value::as_array) {
                h.wake = wake::from_reply(said);
            }
        });
        return Ok(json!({ "name": data["name"], "perms": data["perms"], "host": host.name, "away": away }));
    }
    Err(fail(0, if errors.is_empty() { format!("{} is not reachable", host.name) } else { errors.join("; ") }))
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
    call(&host, &method, &path, body.as_ref()).await
}

/// One API call to a host, signed in (again, once, if the session lapsed).
async fn call(host: &Host, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
    for attempt in 0..2 {
        if session(&host.id).is_none() {
            sign_in_to(host).await?;
        }
        let (token, address) = session(&host.id).ok_or_else(|| fail(401, "not signed in"))?;
        let reply = net::request(&address, host.port, &host.id, method, path, Some(&token), body, Duration::from_secs(25))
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

/// Where this device stands with a host after a lost connection, for the
/// viewer's trying again: "ready" (it can connect), "asks" (the host would
/// first ask the person there) or "offline". It never signs in, so it never
/// puts that question on the host's screen, and it moves the session to the
/// address the host answers on now (this device may have changed networks).
#[tauri::command]
async fn standing(host_id: String) -> Result<&'static str, String> {
    let host = store::find_host(&host_id).map_err(err0)?;
    let now = probe(host_id).await?;
    let Some(address) = now["address"].as_str().filter(|_| now["online"] == true) else { return Ok("offline") };
    if let Some((token, _)) = session(&host.id) {
        match net::request(address, host.port, &host.id, "GET", "/api/windows", Some(&token), None, Duration::from_secs(10)).await {
            Ok(reply) if reply.status == 401 => set_session(&host.id, None),
            Ok(reply) if reply.status >= 500 => return Ok("offline"), // still starting
            Ok(_) => {
                set_session(&host.id, Some((token, address.to_string())));
                return Ok("ready");
            }
            Err(_) => return Ok("offline"),
        }
    }
    Ok(if host.perms.unattended { "ready" } else { "asks" })
}

/// STUN and TURN servers for the video, when the host was reached through its
/// rendezvous server (the two devices are on different networks). `null` when
/// connected directly: the local network and Tailscale need none.
#[tauri::command]
async fn ice_servers(host_id: String) -> Result<Value, String> {
    if !session(&host_id).is_some_and(|(_, address)| address == net::RENDEZVOUS) {
        return Ok(Value::Null);
    }
    let asked = tauri::async_runtime::spawn_blocking(move || server_get(&host_id, "/v1/ice")).await;
    Ok(match asked {
        Ok(Ok(servers)) if servers["iceServers"].is_array() => servers,
        // Without the server's list, STUN alone still finds most direct paths.
        _ => json!({ "iceServers": [{ "urls": ["stun:stun.cloudflare.com:3478"] }], "relay": false }),
    })
}

#[tauri::command]
fn rename_host(host_id: String, name: String) -> Result<(), String> {
    phonehost::lock::guard()?;
    let name: String = name.chars().filter(|c| !c.is_control()).take(48).collect();
    store::update_host(&host_id, |h| h.name = name.trim().to_string()).map_err(err0)
}

#[tauri::command]
fn forget_host(host_id: String) -> Result<(), String> {
    phonehost::lock::guard()?;
    set_session(&host_id, None);
    store::change_hosts(|hosts| hosts.retain(|h| h.id != host_id)).map_err(err0)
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

/// Linux: the web view decodes video through GStreamer, and it takes a
/// graphics-card decoder whenever one is registered, whether or not it works
/// on this machine (NVIDIA's under WSL, VA-API with no driver behind it). One
/// that fails shows nothing at all, and giving the processor's decoders a
/// higher rank does not change the web view's mind. So the graphics-card
/// H.264 decoders are taken out of the running: the processor's own (libav or
/// OpenH264) works everywhere, and a remote screen costs a modern processor
/// little. `OWNDESK_HARDWARE_DECODE=1` leaves GStreamer's own choice alone,
/// as does setting `GST_PLUGIN_FEATURE_RANK` yourself.
#[cfg(target_os = "linux")]
fn prefer_software_decoding() {
    const NOT_THESE: &str =
        "nvh264dec:NONE,nvh264sldec:NONE,vah264dec:NONE,vaapih264dec:NONE,v4l2h264dec:NONE,v4l2slh264dec:NONE,qsvh264dec:NONE,msdkh264dec:NONE";
    if std::env::var_os("OWNDESK_HARDWARE_DECODE").is_some() || std::env::var_os("GST_PLUGIN_FEATURE_RANK").is_some() {
        return;
    }
    // SAFETY: the first thing `run` does, before any other thread exists.
    unsafe { std::env::set_var("GST_PLUGIN_FEATURE_RANK", NOT_THESE) };
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "linux")]
    prefer_software_decoding();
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
    // Linux: this computer can be a host, as a phone can (phonehost).
    #[cfg(target_os = "linux")]
    let builder = builder.plugin(tauri_plugin_clipboard_manager::init()).setup(|app| {
        let _ = phonehost::APP.set(app.handle().clone());
        phonehost::start_if_enabled();
        // Company-locked: the app starts at sign-in (minimised), and that
        // entry is kept in place (phonehost/keeprun.rs).
        phonehost::keeprun::watch();
        if std::env::args().any(|a| a == phonehost::keeprun::MINIMISED) {
            use tauri::Manager;
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.minimize();
            }
        }
        Ok(())
    });
    // Files dropped on a window are the only paths the page may ask to send.
    #[cfg(desktop)]
    let builder = builder.on_window_event(|window, event| {
        if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = event {
            transfer::dropped(window.label(), paths);
        }
        // Linux: this computer's host lives in the app. Company-locked,
        // closing the main window minimises it instead, so the host stays on.
        if let tauri::WindowEvent::CloseRequested { api, .. } = event
            && cfg!(target_os = "linux")
            && window.label() == "main"
            && phonehost::lock::locked()
        {
            api.prevent_close();
            let _ = window.minimize();
        }
    });
    // Desktop only: each remote app in a window of its own.
    #[cfg(desktop)]
    let builder = builder.invoke_handler(tauri::generate_handler![
        list_hosts,
        probe,
        finder::discover,
        device_name,
        device_id,
        system_bars,
        pair,
        sign_in,
        host_request,
        ice_servers,
        standing,
        rename_host,
        forget_host,
        decode_qr,
        wake::wake,
        appwindow::open_app_window,
        appwindow::fit_app_window,
        appwindow::set_app_title,
        appwindow::close_app_window,
        thispc::pc_status,
        thispc::pc_do,
        transfer::clip_watch,
        transfer::clip_unwatch,
        transfer::clip_send,
        transfer::clip_paste,
        transfer::clip_fetch_private,
        transfer::send_files,
        transfer::get_files,
        filemgr::fs_list,
        filemgr::fs_mkdir,
        filemgr::fs_rename,
        filemgr::fs_delete,
        filemgr::fs_upload,
        filemgr::fs_download,
        filemgr::fs_cancel,
        transfer::show_in_folder,
        link::link_probe,
        link::save_link_report,
        link::link_reports,
        nativertc::rtc_open,
        nativertc::rtc_answer,
        nativertc::rtc_send,
        nativertc::rtc_key,
        nativertc::rtc_stats,
        nativertc::rtc_close,
        phonehost::server::phone_host_status,
        phonehost::server::phone_host_start,
        phonehost::server::phone_host_stop,
        phonehost::server::phone_host_pair,
        phonehost::server::phone_host_devices,
        phonehost::server::phone_host_revoke,
        phonehost::server::phone_host_set,
        phonehost::server::phone_host_rename,
        phonehost::server::phone_host_visible,
        phonehost::server::phone_host_log,
        phonehost::server::phone_rendezvous,
        phonehost::server::phone_rendezvous_set,
        phonehost::server::phone_rendezvous_use,
        phonehost::server::phone_rendezvous_off,
        phonehost::server::phone_battery_status,
        phonehost::server::phone_battery_ask,
        phonehost::server::phone_state,
        phonehost::server::phone_open_settings,
        phonehost::server::phone_ask_sound,
        phonehost::server::phone_lock_status,
        phonehost::server::phone_lock_set,
        phonehost::server::phone_lock_open,
        phonehost::server::phone_lock_shut,
        phonehost::server::phone_lock_remove,
        phonehost::server::phone_lock_admin,
        update::update_version,
        update::update_check,
        update::update_install
    ]);
    #[cfg(mobile)]
    let builder = builder.invoke_handler(tauri::generate_handler![
        list_hosts,
        probe,
        finder::discover,
        device_name,
        device_id,
        system_bars,
        pair,
        sign_in,
        host_request,
        ice_servers,
        standing,
        rename_host,
        forget_host,
        decode_qr,
        wake::wake,
        transfer::clip_watch,
        transfer::clip_unwatch,
        transfer::clip_send,
        transfer::clip_paste,
        transfer::clip_fetch_private,
        transfer::send_files,
        transfer::get_files,
        filemgr::fs_list,
        filemgr::fs_mkdir,
        filemgr::fs_rename,
        filemgr::fs_delete,
        filemgr::fs_upload,
        filemgr::fs_download,
        filemgr::fs_cancel,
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
        phonehost::server::phone_host_visible,
        phonehost::server::phone_host_log,
        phonehost::server::phone_rendezvous,
        phonehost::server::phone_rendezvous_set,
        phonehost::server::phone_rendezvous_use,
        phonehost::server::phone_rendezvous_off,
        phonehost::server::phone_battery_status,
        phonehost::server::phone_battery_ask,
        phonehost::server::phone_state,
        phonehost::server::phone_open_settings,
        phonehost::server::phone_ask_sound,
        phonehost::server::phone_lock_status,
        phonehost::server::phone_lock_set,
        phonehost::server::phone_lock_open,
        phonehost::server::phone_lock_shut,
        phonehost::server::phone_lock_remove,
        phonehost::server::phone_lock_admin,
        update::update_version,
        update::update_check,
        update::update_install,
        #[cfg(target_os = "android")]
        update::update_install_file
    ]);
    builder
        .run(tauri::generate_context!())
        .expect("error while running OwnDesk");
}

#[cfg(test)]
mod page_tests {
    /// In the app, `confirm()` answers later (the dialog plugin replaces it):
    /// without `await`, what it returns counts as a yes before anyone has seen
    /// the question.
    #[test]
    fn every_question_waits_for_its_answer() {
        let pages = [
            ("home", include_str!("../../ui/home.html")),
            ("pc", include_str!("../../ui/pc.html")),
            ("phone", include_str!("../../ui/phone.html")),
            ("viewer", include_str!("../../../web/index.html")),
        ];
        for (page, text) in pages {
            for (at, _) in text.match_indices("confirm(") {
                let line = text[..at].matches('\n').count() + 1;
                assert!(text[..at].ends_with("await "), "{page}, line {line}: confirm() without await");
            }
        }
        // And the pages may ask it at all.
        assert!(include_str!("../capabilities/default.json").contains("\"dialog:allow-message\""));
    }
}
