//! The phone host's HTTPS server and the app commands behind the "This phone"
//! page: turn the host on and off, make pairing codes, and manage the devices
//! allowed to connect.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::{Mutex, Once};

use axum::Router;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use super::audit::{self, Event};
use super::{auth, rendezvous, store, tls};

/// The first port tried; another free one is used (and kept) if it is taken.
const DEFAULT_PORT: u16 = 8080;

static RUNNING: Mutex<Option<tauri::async_runtime::JoinHandle<()>>> = Mutex::new(None);
static PROBLEM: Mutex<Option<String>> = Mutex::new(None);
static SETUP: Once = Once::new();
static WATCHING: Once = Once::new();

fn host_dir() -> PathBuf {
    crate::store::dir().join("host")
}

fn read(name: &str) -> Option<String> {
    std::fs::read_to_string(host_dir().join(name)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// The phone's name as devices see it: chosen on the This phone page, or the
/// name the phone itself has (Settings > About phone).
fn phone_name() -> String {
    static OWN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    read("host-name.txt").unwrap_or_else(|| {
        OWN.get_or_init(|| {
            #[cfg(target_os = "android")]
            if let Ok(name) = crate::keystore::device_info() {
                if !name.trim().is_empty() {
                    return name.trim().to_string();
                }
            }
            // Linux: the computer's own name.
            #[cfg(target_os = "linux")]
            if let Some(name) = std::fs::read_to_string("/proc/sys/kernel/hostname").ok().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()) {
                return name;
            }
            std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Android phone".into())
        })
        .clone()
    })
}

/// Tells the host's store where its folder is. First, before anything that
/// writes the log or reads the host's files: the store keeps the first folder
/// it is asked about.
pub(super) fn setup() {
    SETUP.call_once(|| {
        store::set_platform(store::Platform {
            data_dir: host_dir(),
            host_name: phone_name,
            seal: crate::store::protect,
            unseal: crate::store::unprotect,
        });
        // A fresh run of the app shuts the Company lock settings again.
        super::lock::clear_session();
    });
}

fn port() -> u16 {
    read("port.txt").and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT)
}

fn bind() -> std::io::Result<std::net::TcpListener> {
    let saved = port();
    let mut last = None;
    for port in std::iter::once(saved).chain(DEFAULT_PORT..DEFAULT_PORT + 20) {
        match std::net::TcpListener::bind(("0.0.0.0", port)) {
            Ok(listener) => {
                if port != saved {
                    let _ = store::write_atomic(&host_dir().join("port.txt"), port.to_string().as_bytes());
                }
                return Ok(listener);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no free port")))
}

fn router() -> Router {
    Router::new()
        .route("/", get(page))
        .route("/index.html", get(page))
        .route("/api/hello", get(auth::hello))
        .route("/api/pair", post(auth::pair))
        .route("/api/challenge", get(auth::challenge))
        .route("/api/auth", post(auth::sign_in))
        .route("/api/windows", get(windows))
        .route("/api/session", post(session))
        .route("/api/clipboard", get(super::transfer::poll).post(super::transfer::set_text))
        .route("/api/clipboard/image", get(super::transfer::nothing).post(super::transfer::set_picture))
        .route("/api/clipboard/file", get(super::transfer::nothing))
        .route("/api/files/start", post(super::transfer::start))
        .route(
            "/api/files/chunk",
            post(super::transfer::chunk).layer(axum::extract::DefaultBodyLimit::max((4 << 20) + (64 << 10))),
        )
        .route("/api/files/finish", post(super::transfer::finish))
        .route("/api/files/cancel", post(super::transfer::cancel))
}

/// The browser viewer, for devices without the app.
async fn page() -> Html<&'static str> {
    Html(include_str!("../../../../web/index.html"))
}

async fn windows(_device: auth::Authed) -> Response {
    // A viewer opens a host's only entry straight away when it is called
    // "Phone screen", and shows a phone's controls for it; a computer's is
    // an ordinary screen.
    let title = if cfg!(target_os = "linux") { "Screen" } else { "Phone screen" };
    axum::Json(json!([{ "kind": "screen", "id": 1, "title": title, "process": store::host_name() }])).into_response()
}

#[derive(Deserialize)]
struct SessionRequest {
    offer: webrtc::peer_connection::RTCSessionDescription,
}

/// Starts a session: the viewer's WebRTC offer in, the answer out.
async fn session(
    auth::Authed(device): auth::Authed,
    pass: auth::Pass,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    axum::Extension(route): axum::Extension<tls::Route>,
    axum::Json(request): axum::Json<SessionRequest>,
) -> Response {
    let owner = super::session::Owner {
        device_id: device.id,
        name: device.name,
        control: device.perms.control,
        unattended: device.perms.unattended,
        pass,
    };
    // A viewer that came through the rendezvous server is on another network.
    let ice = if route == tls::Route::Rendezvous { Some(super::rendezvous::ice_servers().await) } else { None };
    match super::session::create(request.offer, owner, peer.ip(), ice).await {
        Ok(answer) => axum::Json(answer).into_response(),
        Err(e) if e.is::<super::session::SignedOut>() => auth::unauthorised(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

fn start() -> Result<(), String> {
    // Screenshots for the picture arrived in Android 11.
    #[cfg(target_os = "android")]
    if crate::keystore::sdk().unwrap_or(0) < 30 {
        return Err("This phone needs Android 11 or later to be controlled.".into());
    }
    // A screen OwnDesk can show and work: X11, or Wayland through its portal.
    #[cfg(target_os = "linux")]
    super::linuxside::usable()?;
    setup();
    let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    if running.as_ref().is_some_and(|h| !h.inner().is_finished()) {
        return Ok(());
    }
    let identity = tls::identity().map_err(|e| format!("{e:#}"))?;
    let _ = auth::FINGERPRINT.set(identity.fingerprint.clone());
    let listener = bind().map_err(|e| format!("Could not open a port for other devices: {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map(|a| a.port()).unwrap_or_else(|_| port());
    *PROBLEM.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *running = Some(tauri::async_runtime::spawn(async move {
        WATCHING.call_once(auth::watch_revocations);
        super::bridge::start().await;
        let result = match tokio::net::TcpListener::from_std(listener) {
            // Devices searching the local network get an answer for as long
            // as the host is on.
            Ok(listener) => tokio::select! {
                served = tls::serve(listener, &identity, router()) => served,
                _ = super::discovery::serve(port) => Ok(()),
            },
            Err(e) => Err(e.into()),
        };
        if let Err(e) = result {
            *PROBLEM.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{e:#}"));
        }
    }));
    let _ = store::write_atomic(&host_dir().join("enabled"), b"on");
    audit::record(Event::Changed, super::named!("this ", "'s host was turned on"));
    #[cfg(target_os = "android")]
    let _ = crate::keystore::host_service(true, &service_text());
    Ok(())
}

/// Stops the server. `from_service`: the notification's Stop button already
/// stopped the Android service.
fn stop(from_service: bool) {
    if let Some(handle) = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).take() {
        handle.abort(); // and with it every connection (`tls::serve`)
    }
    // Signed out first, so a session being set up is refused, not missed.
    auth::forget_everyone();
    super::session::end_all();
    let _ = std::fs::remove_file(host_dir().join("enabled"));
    if crate::store::dir().exists() {
        audit::record(Event::Changed, super::named!("this ", "'s host was turned off"));
    }
    #[cfg(target_os = "android")]
    if !from_service {
        let _ = crate::keystore::host_service(false, "");
    }
    let _ = from_service;
}

fn running() -> bool {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|h| !h.inner().is_finished())
}

/// What the notification says while the host is on.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn service_text() -> String {
    let n = store::load_devices().len();
    match n {
        0 => "On, with no devices paired yet. Tap to pair one.".into(),
        1 => "1 paired device can connect to this phone.".into(),
        n => format!("{n} paired devices can connect to this phone."),
    }
}

/// App start: if the host was on, turn it back on (off the UI thread: it
/// talks to the Android side, which answers on the UI thread).
pub fn start_if_enabled() {
    // Before the log below can be written: the host's folder.
    setup();
    super::lock::note_tampering();
    if host_dir().join("enabled").exists() || super::lock::locked() {
        tauri::async_runtime::spawn_blocking(|| {
            if let Err(e) = start() {
                *PROBLEM.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
            }
        });
    }
}

/// The notification's Stop button (HostService.kt) calls this.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_io_github_benmprojects_owndesk_HostService_nativeStop(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) {
    // Locked by IT: the host stays on (the button is hidden then, but an old
    // notification may still show it).
    if super::lock::locked() {
        return;
    }
    stop(true);
}

// ── addresses ───────────────────────────────────────────────────────────────

/// The address the system would use to reach `target` (no packet is sent).
fn source_address(target: &str) -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect(target).ok()?;
    socket.local_addr().ok().map(|a: SocketAddr| a.ip())
}

/// This phone's Wi-Fi address and, if Tailscale is on, its Tailscale address.
fn addresses() -> Vec<String> {
    let mut out = Vec::new();
    // On Android, ask the phone for its networks (a VPN such as Tailscale
    // doesn't always show up the other way).
    #[cfg(target_os = "android")]
    if let Ok(text) = crate::keystore::addresses() {
        let list: Vec<Value> = serde_json::from_str(&text).unwrap_or_default();
        let mut lan = Vec::new();
        let mut tailscale = Vec::new();
        for entry in list {
            let Some(Ok(IpAddr::V4(v4))) = entry["ip"].as_str().map(str::parse::<IpAddr>) else { continue };
            let [a, b, ..] = v4.octets();
            if a == 100 && (64..128).contains(&b) {
                tailscale.push(v4.to_string());
            } else if v4.is_private() {
                lan.push(v4.to_string());
            }
        }
        out.extend(lan);
        out.extend(tailscale);
        if !out.is_empty() {
            return out;
        }
    }
    if let Some(IpAddr::V4(v4)) = source_address("8.8.8.8:53") {
        let [a, b, ..] = v4.octets();
        if v4.is_private() || (a == 100 && (64..128).contains(&b)) {
            out.push(v4.to_string());
        }
    }
    if let Some(IpAddr::V4(v4)) = source_address("100.100.100.100:53") {
        let [a, b, ..] = v4.octets();
        if a == 100 && (64..128).contains(&b) && !out.contains(&v4.to_string()) {
            out.push(v4.to_string());
        }
    }
    out
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.()".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

// ── commands ────────────────────────────────────────────────────────────────

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[tauri::command]
pub async fn phone_host_status() -> Value {
    status()
}

fn status() -> Value {
    setup();
    let fingerprint = std::fs::read(host_dir().join("host.cer"))
        .ok()
        .map(|cert| store::sha256(&cert).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"));
    json!({
        "running": running(),
        "enabled": host_dir().join("enabled").exists(),
        "name": store::host_name(),
        "port": port(),
        "addresses": addresses(),
        "fingerprint": fingerprint,
        "devices": store::load_devices().len(),
        "visible": super::discovery::visible(),
        "problem": PROBLEM.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        "android": cfg!(target_os = "android"),
        "locked": super::lock::locked(),
        "open": super::lock::open(),
    })
}

// ── the company lock ────────────────────────────────────────────────

#[tauri::command]
pub async fn phone_lock_status() -> Value {
    setup();
    super::lock::status()
}

/// Locks this phone for `devices` (by id; they get control and unattended
/// access) and the saved PCs `hosts`, behind `pin`. Turns the host on, and on
/// Android asks to make OwnDesk a device admin (Android's own prompt).
#[tauri::command]
pub async fn phone_lock_set(pin: String, devices: Vec<String>, hosts: Vec<String>) -> Result<Value, String> {
    setup();
    tauri::async_runtime::spawn_blocking(move || {
        super::lock::set(&pin, &devices, &hosts)?;
        // The engine records which PCs are kept; trimming this app's own
        // saved-host list is the app's concern, not the shared engine's.
        crate::store::change_hosts(|list| list.retain(|h| hosts.contains(&h.id))).map_err(|e| e.to_string())?;
        // Linux: from now on the app starts at sign-in, minimised.
        if cfg!(target_os = "linux") {
            super::keeprun::reassert(true);
        }
        start()?;
        #[cfg(target_os = "android")]
        let _ = crate::keystore::host_service(true, &service_text());
        #[cfg(target_os = "android")]
        let _ = crate::keystore::device_admin("on");
        Ok::<_, String>(())
    })
    .await
    .map_err(err)??;
    Ok(super::lock::status())
}

/// Opens the settings for a few minutes with the PIN.
#[tauri::command]
pub async fn phone_lock_open(pin: String) -> Result<Value, String> {
    setup();
    tauri::async_runtime::spawn_blocking(move || super::lock::unlock_for_a_while(&pin)).await.map_err(err)??;
    Ok(super::lock::status())
}

#[tauri::command]
pub async fn phone_lock_shut() -> Value {
    super::lock::shut();
    super::lock::status()
}

/// Removes the lock with the PIN, and lets go of the device admin (so
/// OwnDesk can be uninstalled again).
#[tauri::command]
pub async fn phone_lock_remove(pin: String) -> Result<Value, String> {
    setup();
    tauri::async_runtime::spawn_blocking(move || super::lock::remove(&pin)).await.map_err(err)??;
    // Linux: no longer starts at sign-in.
    if cfg!(target_os = "linux") {
        super::keeprun::reassert(false);
    }
    #[cfg(target_os = "android")]
    let _ = crate::keystore::device_admin("off");
    #[cfg(target_os = "android")]
    let _ = crate::keystore::host_service(running(), &service_text());
    Ok(super::lock::status())
}

/// Asks again to make OwnDesk a device admin (if it was switched off).
#[tauri::command]
pub async fn phone_lock_admin() -> Result<Value, String> {
    #[cfg(target_os = "android")]
    crate::keystore::device_admin("on").map_err(err)?;
    Ok(super::lock::status())
}

#[tauri::command]
pub async fn phone_host_start() -> Result<Value, String> {
    start()?;
    Ok(status())
}

#[tauri::command]
pub async fn phone_host_stop() -> Result<Value, String> {
    super::lock::guard()?;
    stop(false);
    Ok(status())
}

#[derive(Deserialize)]
pub struct PairOptions {
    control: bool,
    unattended: bool,
    clipboard: bool,
    files: bool,
    minutes: u64,
}

/// A one-time pairing code, as a link and a QR code (SVG).
#[tauri::command]
pub async fn phone_host_pair(options: PairOptions) -> Result<Value, String> {
    super::lock::guard()?;
    start()?;
    let perms = store::Perms {
        control: options.control,
        unattended: options.unattended,
        clipboard: options.clipboard,
        files: options.files,
        browse: false, // the file manager is for a PC
    };
    let minutes = options.minutes.clamp(1, 60);
    let code = store::new_pairing(perms, minutes).map_err(err)?;
    let fingerprint = tls::fingerprint().map_err(err)?;
    let addresses = addresses();
    let Some(first) = addresses.first() else {
        return Err(if cfg!(target_os = "linux") {
            "This computer has no network or Tailscale address. Connect it to a network (or turn Tailscale on) and try again."
        } else {
            "This phone has no Wi-Fi or Tailscale address. Connect it to Wi-Fi (or turn Tailscale on) and try again."
        }
        .into());
    };
    let mut url = format!(
        "https://{first}:{}/#pair={code}&fp={fingerprint}&host={}",
        port(),
        percent_encode(&store::host_name())
    );
    if addresses.len() > 1 {
        url.push_str(&format!("&alt={}", addresses[1..].join(",")));
    }
    // With a rendezvous server set, the device can also reach this phone
    // from another network.
    url.push_str(&rendezvous::link_part());
    let svg = qrcode::QrCode::new(url.as_bytes())
        .map_err(err)?
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(260, 260)
        .quiet_zone(true)
        .dark_color(qrcode::render::svg::Color("#111"))
        .light_color(qrcode::render::svg::Color("#fff"))
        .build();
    audit::record(Event::Changed, &format!("made a pairing code for {minutes} min with {}", perms.describe()));
    #[cfg(target_os = "android")]
    let _ = crate::keystore::host_service(true, &service_text());
    Ok(json!({ "url": url, "svg": svg, "expires": store::now_secs() + minutes * 60, "perms": perms }))
}

/// The phone host's rendezvous server: its address and whether the phone is
/// connected to it, plus the servers of paired PCs, offered as one-tap choices.
fn rendezvous_json() -> Value {
    setup();
    let current = rendezvous::load();
    let mut offers: Vec<Value> = Vec::new();
    for host in crate::store::load_hosts() {
        let Some(server) = host.rendezvous else { continue };
        if current.as_ref().is_some_and(|c| c.url == server.url) || offers.iter().any(|o| o["url"] == server.url.as_str()) {
            continue;
        }
        offers.push(json!({ "host": host.id, "name": host.name, "url": server.url }));
    }
    json!({
        "url": current.map(|c| c.url),
        "status": if running() { json!(rendezvous::status()) } else { json!({ "state": "off" }) },
        "offers": offers,
    })
}

#[tauri::command]
pub async fn phone_rendezvous() -> Value {
    rendezvous_json()
}

/// Uses a rendezvous server typed in by hand.
#[tauri::command]
pub async fn phone_rendezvous_set(url: String, key: String) -> Result<Value, String> {
    super::lock::guard()?;
    setup();
    let server = rendezvous::save(&url, &key).map_err(err)?;
    audit::record(Event::Changed, &format!("rendezvous server set to {}", server.url));
    Ok(rendezvous_json())
}

/// Uses the same rendezvous server as a PC this phone is paired with.
#[tauri::command]
pub async fn phone_rendezvous_use(host_id: String) -> Result<Value, String> {
    super::lock::guard()?;
    setup();
    let server = crate::store::find_host(&host_id).map_err(err)?.rendezvous.ok_or("That PC has no rendezvous server.")?;
    let saved = rendezvous::save(&server.url, &server.key().map_err(err)?).map_err(err)?;
    audit::record(Event::Changed, &format!("rendezvous server set to {}", saved.url));
    Ok(rendezvous_json())
}

#[tauri::command]
pub async fn phone_rendezvous_off() -> Result<Value, String> {
    super::lock::guard()?;
    setup();
    rendezvous::clear().map_err(err)?;
    audit::record(Event::Changed, "rendezvous server removed");
    Ok(rendezvous_json())
}

#[tauri::command]
pub async fn phone_host_devices() -> Value {
    devices_json()
}

fn devices_json() -> Value {
    setup();
    json!(store::load_devices())
}

#[tauri::command]
pub async fn phone_host_revoke(id: String) -> Result<Value, String> {
    super::lock::guard()?;
    setup();
    let device = store::update_devices(|devices| {
        let device = store::lookup(devices, &id)?.clone();
        devices.retain(|d| d.id != device.id);
        Ok(device)
    })
    .map_err(err)?;
    auth::forget(&device.id);
    super::session::end_device(&device.id, super::named!("This device was removed on the ", "."));
    audit::record(Event::Revoked, &format!("removed \"{}\" ({})", device.name, device.id));
    #[cfg(target_os = "android")]
    if running() {
        let _ = crate::keystore::host_service(true, &service_text());
    }
    Ok(devices_json())
}

#[tauri::command]
pub async fn phone_host_set(id: String, perms: store::Perms) -> Result<Value, String> {
    super::lock::guard()?;
    // A locked phone's devices keep control and unattended access: that is
    // what it is locked for.
    let perms = if super::lock::locked() { store::Perms { control: true, unattended: true, ..perms } } else { perms };
    setup();
    let (name, device_id, before) = store::update_devices(|devices| {
        let device = store::lookup(devices, &id)?;
        let before = device.perms;
        device.perms = perms;
        Ok((device.name.clone(), device.id.clone(), before))
    })
    .map_err(err)?;
    audit::record(Event::Changed, &format!("\"{name}\" ({device_id}): {} -> {}", before.describe(), perms.describe()));
    // It lost something it may be using: it connects again with what it has.
    if (before.control && !perms.control) || (before.unattended && !perms.unattended) {
        auth::forget(&device_id);
        super::session::end_device(&device_id, auth::CHANGED);
    }
    Ok(devices_json())
}

/// Whether devices searching the local network find this phone.
#[tauri::command]
pub async fn phone_host_visible(on: bool) -> Result<Value, String> {
    super::lock::guard()?;
    setup();
    super::discovery::set_visible(on).map_err(err)?;
    audit::record(Event::Changed, if on { super::named!("this ", " now answers devices searching the network") } else { super::named!("this ", " no longer answers devices searching the network") });
    Ok(status())
}

#[tauri::command]
pub async fn phone_host_rename(name: String) -> Result<Value, String> {
    super::lock::guard()?;
    setup();
    let name = store::clean_name(&name);
    store::write_atomic(&host_dir().join("host-name.txt"), name.as_bytes()).map_err(err)?;
    Ok(status())
}

/// The phone's picture and control as the This phone page shows them.
#[tauri::command]
pub async fn phone_state() -> Value {
    #[cfg(target_os = "android")]
    if let Ok(text) = crate::keystore::phone_state() {
        if let Ok(mut value) = serde_json::from_str::<Value>(&text) {
            value["bridge"] = super::bridge::status();
            return value;
        }
    }
    json!({ "accessibility": false, "accessibilityEnabled": false, "mode": "idle", "bridge": super::bridge::status() })
}

/// Shows Android's prompt to let OwnDesk capture the phone's sound.
#[tauri::command]
pub async fn phone_ask_sound() -> Result<(), String> {
    #[cfg(target_os = "android")]
    return crate::keystore::ask_sound().map(|_| ()).map_err(err);
    #[cfg(not(target_os = "android"))]
    Err("Only on Android.".into())
}

/// Opens Android's Accessibility settings ("accessibility") or OwnDesk's App
/// info ("app", where "Allow restricted settings" is).
#[tauri::command]
pub async fn phone_open_settings(which: String) -> Result<(), String> {
    #[cfg(target_os = "android")]
    return crate::keystore::open_settings(&which).map_err(err);
    #[cfg(not(target_os = "android"))]
    {
        let _ = which;
        Err("Only on Android.".into())
    }
}

/// Whether Android may stop OwnDesk in the background ("restricted") or not.
#[tauri::command]
pub async fn phone_battery_status() -> String {
    #[cfg(target_os = "android")]
    return crate::keystore::battery("batteryStatus").unwrap_or_else(|_| "unknown".into());
    #[cfg(not(target_os = "android"))]
    "unrestricted".into()
}

/// Shows Android's prompt to let OwnDesk run in the background.
#[tauri::command]
pub async fn phone_battery_ask() -> String {
    #[cfg(target_os = "android")]
    return crate::keystore::battery("askBattery").unwrap_or_else(|e| e.to_string());
    #[cfg(not(target_os = "android"))]
    "not needed".into()
}

/// The latest audit entries, newest first.
#[tauri::command]
pub async fn phone_host_log() -> Value {
    setup();
    let text = std::fs::read_to_string(host_dir().join("audit.log")).unwrap_or_default();
    let entries: Vec<Value> = text.lines().rev().take(50).filter_map(|l| serde_json::from_str(l).ok()).collect();
    json!(entries)
}

#[cfg(test)]
mod tests {
    use super::percent_encode;

    #[test]
    fn names_survive_a_link() {
        assert_eq!(percent_encode("Sam's Phone 12"), "Sam%27s%20Phone%2012");
        assert_eq!(percent_encode("SM-S928B"), "SM-S928B");
    }
}
