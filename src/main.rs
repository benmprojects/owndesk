//! owndesk host: streams one application window to a browser and takes
//! mouse/keyboard input back. See README.md.

mod admin;
mod adminprompt;
mod appctl;
mod appwin;
mod audio;
mod audit;
mod auth;
mod capture;
mod clipwin;
mod consent;
mod desktop;
mod discovery;
mod encoder;
mod files;
mod folder;
mod indicator;
mod input;
mod keys;
mod library;
/// The company lock: IT's settings, behind an admin PIN (shared with the app).
#[allow(dead_code)]
mod lock;
mod privacy;
mod quality;
mod rendezvous;
mod service;
mod session;
mod store;
mod tailcert;
mod tls;
mod transfer;
mod wake;
mod wol;

use std::net::{SocketAddr, UdpSocket};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail};

/// What the host streams: one window the viewer picks, or the whole desktop.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Windows,
    Desktop,
}

static MODE: OnceLock<Mode> = OnceLock::new();

fn mode() -> Mode {
    *MODE.get().unwrap_or(&Mode::Windows)
}

use axum::extract::{ConnectInfo, Json};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::Deserialize;
use webrtc::peer_connection::RTCSessionDescription;

const VIEWER_HTML: &str = include_str!("../web/index.html");

/// The web app manifest and icons, so a phone or tablet can add the viewer to
/// its home screen and open it full screen (an iPhone or iPad has no OwnDesk
/// app). Public, like the page itself: they say nothing about this PC.
const MANIFEST: &str = r##"{
  "name": "OwnDesk",
  "short_name": "OwnDesk",
  "description": "Use this PC's apps from here.",
  "start_url": "/",
  "scope": "/",
  "display": "standalone",
  "background_color": "#0e1116",
  "theme_color": "#0e1116",
  "icons": [
    { "src": "/icon-192.png", "sizes": "192x192", "type": "image/png" },
    { "src": "/icon-512.png", "sizes": "512x512", "type": "image/png" },
    { "src": "/icon-maskable-512.png", "sizes": "512x512", "type": "image/png", "purpose": "maskable" }
  ]
}
"##;
const ICONS: [(&str, &[u8]); 4] = [
    ("/icon-192.png", include_bytes!("../web/icon-192.png")),
    ("/icon-512.png", include_bytes!("../web/icon-512.png")),
    ("/icon-maskable-512.png", include_bytes!("../web/icon-maskable-512.png")),
    ("/apple-touch-icon.png", include_bytes!("../web/apple-touch-icon.png")),
];

async fn manifest() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "application/manifest+json"), (header::CACHE_CONTROL, "max-age=3600")], MANIFEST)
}

fn web_app_routes(mut router: Router) -> Router {
    router = router.route("/viewer.webmanifest", get(manifest));
    for (path, bytes) in ICONS {
        router = router.route(
            path,
            get(move || async move { ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "max-age=86400")], bytes) }),
        );
    }
    router
}
const DEFAULT_PORT: u16 = 8080;

/// In the window helper: the internal key the LocalSystem helper presents.
/// Viewers never reach the window helper (it listens on localhost only).
static HELPER_KEY: OnceLock<String> = OnceLock::new();

/// In the LocalSystem helper under the service: the key for reaching the
/// window helper on localhost. Set only when the service passed one.
static INTERNAL_KEY: OnceLock<String> = OnceLock::new();

/// A random key for the two helpers to share.
fn generate_key() -> String {
    store::b64(&store::random_bytes::<24>())
}

/// The key the service hands a helper. The service sends it on standard
/// input and puts `-` on the command line, where other programs could read
/// it; a key given outright is still taken, for running a helper by hand.
fn internal_key(argument: Option<&String>) -> Option<String> {
    let key = match argument?.as_str() {
        service::KEY_ON_STDIN => {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).ok()?;
            line.trim().to_string()
        }
        given => given.to_string(),
    };
    (key.len() >= 8).then_some(key)
}

fn authorised(headers: &HeaderMap) -> bool {
    let expected = HELPER_KEY.get().map(String::as_bytes).unwrap_or_default();
    let given = headers.get("x-owndesk-key").map(|v| v.as_bytes()).unwrap_or_default();
    !expected.is_empty() && store::same(given, expected)
}

fn denied() -> Response {
    (StatusCode::UNAUTHORIZED, "wrong or missing internal key").into_response()
}

async fn index() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store")], Html(VIEWER_HTML))
}

/// Serves this running host's own binary to a signed-in device, so another
/// machine on the tailnet can pull it from a browser (`?token=<session token>`,
/// since a browser download cannot set a header).
async fn download(auth::Authed(device): auth::Authed) -> Response {
    if !device.perms.files {
        return (StatusCode::FORBIDDEN, "this device is not allowed to transfer files").into_response();
    }
    match std::env::current_exe().and_then(std::fs::read) {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CONTENT_DISPOSITION, "attachment; filename=\"owndesk.exe\""),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The picker's list, for a signed-in device.
async fn windows(_device: auth::Authed) -> Response {
    list_entries().await
}

/// The window helper's list, for the LocalSystem helper.
async fn windows_internal(headers: HeaderMap) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    list_entries().await
}

// ── Clipboard and files ─────────────────────────────────────────────────────
// Done in the signed-in user's session (see transfer.rs), so under the service
// the window helper does them, and files are saved as that user.

/// The copied files the PC last offered, by clipboard sequence number, so a
/// fetch can be audited by name.
static OFFERED: std::sync::Mutex<Option<(u32, Vec<String>)>> = std::sync::Mutex::new(None);

/// What one transfer request needs: (needs the files permission, changes the PC).
fn transfer_needs(method: &axum::http::Method, path: &str) -> Option<(bool, bool)> {
    let post = method == axum::http::Method::POST;
    match path {
        "/api/clipboard" | "/api/clipboard/image" => Some((false, post)),
        "/api/clipboard/file" => Some((true, false)),
        p if p.starts_with("/api/files/") => Some((true, true)),
        _ => None,
    }
}

/// Whether a request asks for the text the PC marked private.
fn asks_for_private(method: &axum::http::Method, pq: &str) -> bool {
    method == axum::http::Method::GET
        && pq.split_once('?').is_some_and(|(path, q)| path == "/api/clipboard" && q.split('&').any(|pair| pair.starts_with("private=")))
}

/// Clipboard sync and file transfer, for a device with a session open.
async fn transfer_api(
    auth::Authed(device): auth::Authed,
    method: axum::http::Method,
    uri: axum::http::Uri,
    body: bytes::Bytes,
) -> Response {
    let path = uri.path().to_string();
    let pq = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_else(|| path.clone());
    let Some((files, changes)) = transfer_needs(&method, &path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if files && !device.perms.files {
        return (StatusCode::FORBIDDEN, "this device is not allowed to transfer files").into_response();
    }
    if !files && !device.perms.clipboard {
        return (StatusCode::FORBIDDEN, "this device is not allowed to use the clipboard").into_response();
    }
    if changes && !device.perms.control {
        return (StatusCode::FORBIDDEN, "this device may only view this PC").into_response();
    }
    // A password copied on the PC is only for a device that could also have
    // pasted it there and looked.
    let private = asks_for_private(&method, &pq);
    if private && !device.perms.control {
        return (StatusCode::FORBIDDEN, "this device may only view this PC").into_response();
    }
    // Only alongside a session, so nothing gets around the consent prompt.
    if !session_open(&device.id).await {
        return (StatusCode::CONFLICT, "connect to the PC first").into_response();
    }
    let who = format!("\"{}\" ({})", device.name, device.id);
    if path == "/api/clipboard/file" {
        let q: std::collections::HashMap<String, String> = uri.query().unwrap_or("").split('&').filter_map(|p| p.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect();
        if q.get("offset").map(String::as_str).unwrap_or("0") == "0" {
            let seq: u32 = q.get("seq").and_then(|s| s.parse().ok()).unwrap_or(0);
            let i: usize = q.get("i").and_then(|s| s.parse().ok()).unwrap_or(usize::MAX);
            let name = OFFERED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(at, _)| *at == seq).and_then(|(_, names)| names.get(i).cloned());
            audit::record(audit::Event::FileSent, &format!("{who} is copying \"{}\" from this PC", name.as_deref().unwrap_or("a copied file")));
        }
    }
    let (status, reply) = if let Some(key) = INTERNAL_KEY.get() {
        // A poll waits up to 25 seconds for the clipboard to change.
        match local_request_within(method.as_str(), &pq, key, Some(&body), Some(Duration::from_secs(40))).await {
            Ok(answer) => answer,
            Err(e) => {
                return (StatusCode::SERVICE_UNAVAILABLE, format!("the clipboard and files are not available right now (is someone signed in?): {e:#}"))
                    .into_response();
            }
        }
    } else {
        let (status, _, reply) = transfer::handle(method.as_str(), &pq, body.to_vec()).await;
        (status, reply)
    };
    // The answer may have been a while coming: a poll waits for the next thing
    // copied, which is not for a device that has been disconnected meanwhile.
    if method == axum::http::Method::GET && !session_open(&device.id).await {
        return (StatusCode::CONFLICT, "connect to the PC first").into_response();
    }
    if status == 200 {
        if private {
            audit::record(audit::Event::FileSent, &format!("{who} fetched text marked private (a password, say) from this PC's clipboard"));
        }
        audit_transfer(&path, &who, &reply);
    }
    let kind = if path == "/api/clipboard/image" || path == "/api/clipboard/file" { "application/octet-stream" } else { "application/json" };
    (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY), [(header::CONTENT_TYPE, kind)], reply).into_response()
}

/// Records files arriving, and remembers the names of files offered.
fn audit_transfer(path: &str, who: &str, reply: &[u8]) {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(reply) else { return };
    match path {
        "/api/clipboard" if value["kind"] == "files" => {
            let names = value["files"].as_array().map(|a| a.iter().map(|f| f["name"].as_str().unwrap_or("").to_string()).collect()).unwrap_or_default();
            *OFFERED.lock().unwrap_or_else(|e| e.into_inner()) = value["seq"].as_u64().map(|seq| (seq as u32, names));
        }
        "/api/files/finish" => {
            for file in value["saved"].as_array().into_iter().flatten() {
                audit::record(
                    audit::Event::FileReceived,
                    &format!("{who} sent \"{}\" ({} bytes) to this PC, saved in Downloads", file["name"].as_str().unwrap_or(""), file["size"]),
                );
            }
        }
        _ => {}
    }
}

// ── The file manager ────────────────────────────────────────────────────────
// Looking through the PC's folders and changing what is in them (files.rs),
// for a device with the "browse files" permission. Done in the signed-in
// user's session like the clipboard and files above.

/// The file manager, for a device with a session open.
async fn fs_api(auth::Authed(device): auth::Authed, method: axum::http::Method, uri: axum::http::Uri, body: bytes::Bytes) -> Response {
    let path = uri.path().to_string();
    let pq = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_else(|| path.clone());
    if !device.perms.browse {
        return (StatusCode::FORBIDDEN, "this device is not allowed to browse this PC's files; turn on Browse files for it on the PC").into_response();
    }
    // Anything that changes the PC is part of controlling it.
    if method == axum::http::Method::POST && !device.perms.control {
        return (StatusCode::FORBIDDEN, "this device may only view this PC").into_response();
    }
    // Only alongside a session, so nothing gets around the consent prompt.
    if !session_open(&device.id).await {
        return (StatusCode::CONFLICT, "connect to the PC first").into_response();
    }
    let who = format!("\"{}\" ({})", device.name, device.id);
    // A file leaving the PC is recorded as it starts to be read.
    if path == "/api/fs/read" && uri.query().is_some_and(|q| q.split('&').any(|pair| pair == "offset=0")) {
        let name = files::query_value(&pq, "path").unwrap_or_default();
        audit::record(audit::Event::FileSent, &format!("{who} is copying \"{name}\" from this PC"));
    }
    let (status, kind, reply) = if let Some(key) = INTERNAL_KEY.get() {
        match local_request_within(method.as_str(), &pq, key, Some(&body), Some(Duration::from_secs(120))).await {
            Ok((status, reply)) => (status, if path == "/api/fs/read" { "application/octet-stream" } else { "application/json" }, reply),
            Err(e) => {
                return (StatusCode::SERVICE_UNAVAILABLE, format!("the PC's files are not available right now (is someone signed in?): {e:#}")).into_response();
            }
        }
    } else {
        files::handle(method.as_str(), &pq, body.to_vec()).await
    };
    if status == 200 {
        audit_fs(&path, &who, &body, &reply);
    }
    (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY), [(header::CONTENT_TYPE, kind)], reply).into_response()
}

/// Records what the file manager changed on the PC.
fn audit_fs(path: &str, who: &str, body: &[u8], reply: &[u8]) {
    let asked = serde_json::from_slice::<serde_json::Value>(body).unwrap_or_default();
    let answered = serde_json::from_slice::<serde_json::Value>(reply).unwrap_or_default();
    match path {
        "/api/fs/done" => audit::record(
            audit::Event::FileReceived,
            &format!("{who} sent \"{}\" ({} bytes) to this PC", answered["path"].as_str().unwrap_or(""), answered["size"]),
        ),
        "/api/fs/mkdir" => audit::record(audit::Event::Changed, &format!("{who} made the folder \"{}\"", answered["path"].as_str().unwrap_or(""))),
        "/api/fs/rename" => audit::record(
            audit::Event::Changed,
            &format!("{who} renamed \"{}\" to \"{}\"", asked["path"].as_str().unwrap_or(""), answered["path"].as_str().unwrap_or("")),
        ),
        "/api/fs/delete" => {
            for gone in asked["paths"].as_array().into_iter().flatten() {
                audit::record(audit::Event::Changed, &format!("{who} moved \"{}\" to the Recycle Bin", gone.as_str().unwrap_or("")));
            }
        }
        _ => {}
    }
}

/// The window helper's side of `fs_api`.
async fn fs_internal(headers: HeaderMap, method: axum::http::Method, uri: axum::http::Uri, body: bytes::Bytes) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    let pq = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
    let (status, kind, reply) = files::handle(method.as_str(), &pq, body.to_vec()).await;
    (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), [(header::CONTENT_TYPE, kind)], reply).into_response()
}

/// The window helper's side of `transfer_api`.
async fn transfer_internal(headers: HeaderMap, method: axum::http::Method, uri: axum::http::Uri, body: bytes::Bytes) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    let pq = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
    let (status, kind, reply) = transfer::handle(method.as_str(), &pq, body.to_vec()).await;
    (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), [(header::CONTENT_TYPE, kind)], reply).into_response()
}

/// The transfer routes, on either server.
fn transfer_routes<S: Clone + Send + Sync + 'static, H, T>(router: Router<S>, handler: H) -> Router<S>
where
    H: axum::handler::Handler<T, S> + Clone,
    T: 'static,
{
    use axum::extract::DefaultBodyLimit;
    use axum::routing::any;
    router
        .route("/api/clipboard", any(handler.clone()).layer(DefaultBodyLimit::max(8 << 20)))
        .route("/api/clipboard/image", any(handler.clone()).layer(DefaultBodyLimit::max(48 << 20)))
        .route("/api/clipboard/file", any(handler.clone()))
        .route("/api/files/{action}", any(handler).layer(DefaultBodyLimit::max(transfer::CHUNK + (64 << 10))))
}

fn fs_routes<S: Clone + Send + Sync + 'static, H, T>(router: Router<S>, handler: H) -> Router<S>
where
    H: axum::handler::Handler<T, S> + Clone,
    T: 'static,
{
    use axum::extract::DefaultBodyLimit;
    use axum::routing::any;
    router.route("/api/fs/{action}", any(handler).layer(DefaultBodyLimit::max(transfer::CHUNK + (64 << 10))))
}

// ── App library ──────────────────────────────────────────────────────────────
// The Start menu's apps, and starting one. Both need the signed-in user's
// session, so under the service the window helper does them.

/// Passes an app-library request to the window helper and its answer back.
async fn proxy_library(method: &str, path: &str, body: Option<&[u8]>) -> Response {
    let Some(key) = INTERNAL_KEY.get() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "the app library is not available on this host").into_response();
    };
    match local_request(method, path, key, body).await {
        Ok((status, reply)) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            [(header::CONTENT_TYPE, "application/json")],
            reply,
        )
            .into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("the app library is not available right now (is someone signed in?): {e:#}"),
        )
            .into_response(),
    }
}

async fn list_apps() -> Response {
    match tokio::task::spawn_blocking(library::list).await {
        Ok(Ok(apps)) => Json(apps).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, format!("could not read the Start menu: {e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize, serde::Serialize)]
struct LaunchRequest {
    id: String,
}

async fn launch_app(id: String) -> Response {
    match tokio::task::spawn_blocking(move || library::launch(&id)).await {
        Ok(Ok(name)) => Json(serde_json::json!({ "launched": name })).into_response(),
        Ok(Err(e)) => (StatusCode::NOT_FOUND, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The app library, for a signed-in device.
async fn apps(_device: auth::Authed) -> Response {
    if INTERNAL_KEY.get().is_some() {
        return proxy_library("GET", "/api/apps", None).await;
    }
    list_apps().await
}

/// Starts an app from the library, for a device allowed to control the PC.
async fn launch(auth::Authed(device): auth::Authed, Json(request): Json<LaunchRequest>) -> Response {
    if !device.perms.control {
        return (StatusCode::FORBIDDEN, "this device may only view this PC").into_response();
    }
    let id: String = request.id.chars().filter(|c| c.is_ascii_hexdigit()).take(16).collect();
    audit::record(audit::Event::SessionStarted, &format!("\"{}\" ({}) started app {id} from the app library", device.name, device.id));
    if INTERNAL_KEY.get().is_some() {
        let body = serde_json::to_vec(&LaunchRequest { id }).unwrap_or_default();
        return proxy_library("POST", "/api/launch", Some(&body)).await;
    }
    launch_app(id).await
}

#[derive(Deserialize, serde::Serialize)]
struct IconsRequest {
    ids: Vec<String>,
}

async fn app_icons(ids: Vec<String>) -> Response {
    match tokio::task::spawn_blocking(move || library::icons(&ids)).await {
        Ok(Ok(icons)) => Json(icons).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// Icons for some apps in the library (the ones on screen), by id.
async fn icons(_device: auth::Authed, Json(request): Json<IconsRequest>) -> Response {
    let ids: Vec<String> = request.ids.into_iter().take(100).collect();
    if INTERNAL_KEY.get().is_some() {
        let body = serde_json::to_vec(&IconsRequest { ids }).unwrap_or_default();
        return proxy_library("POST", "/api/app-icons", Some(&body)).await;
    }
    app_icons(ids).await
}

async fn icons_internal(headers: HeaderMap, Json(request): Json<IconsRequest>) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    app_icons(request.ids).await
}

async fn apps_internal(headers: HeaderMap) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    list_apps().await
}

async fn launch_internal(headers: HeaderMap, Json(request): Json<LaunchRequest>) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    launch_app(request.id).await
}

async fn list_entries() -> Response {
    // In desktop mode the picker lists screens instead of windows, so the same
    // page works for both modes.
    // Under the service, the signed-in user's app windows follow the screens.
    if mode() == Mode::Desktop {
        let monitors = tokio::task::spawn_blocking(desktop::monitors).await;
        let mut entries = screen_list(monitors.ok().and_then(Result::ok).unwrap_or_default());
        entries.extend(helper_windows().await.unwrap_or_default());
        return Json(entries).into_response();
    }
    match tokio::task::spawn_blocking(capture::list_windows).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The picker entries for desktop mode. Id 0 is every monitor side by side
/// (listed only when there is more than one); id `n` is the n-th monitor from
/// the left. If the monitors can't be listed, id 0 alone still works.
fn screen_list(monitors: Vec<desktop::Monitor>) -> Vec<serde_json::Value> {
    let mut entries = Vec::new();
    if monitors.len() > 1 {
        let all = monitors.iter().map(|m| m.rect).reduce(desktop::Rect::union);
        let size = all.map(|r| format!("{}×{}", r.width, r.height)).unwrap_or_default();
        entries.push(serde_json::json!({
            "id": 0,
            "kind": "screen",
            "title": format!("All {} screens", monitors.len()),
            "process": format!("side by side as arranged in Windows · {size} · includes the lock screen"),
        }));
    }
    for (i, monitor) in monitors.iter().enumerate() {
        let main = if monitor.primary { " (main)" } else { "" };
        entries.push(serde_json::json!({
            "id": i + 1,
            "kind": "screen",
            "title": format!("Screen {}{main}", i + 1),
            "process": format!("{}×{} · {}", monitor.rect.width, monitor.rect.height, monitor.name),
        }));
    }
    if entries.is_empty() {
        entries.push(serde_json::json!({
            "id": 0,
            "kind": "screen",
            "title": "Full desktop",
            "process": "the whole screen, including the lock screen",
        }));
    }
    entries
}

/// The signed-in user's app windows, from the window helper, marked as windows.
/// None when there is no window helper (nobody signed in, or not under the
/// service).
async fn helper_windows() -> Option<Vec<serde_json::Value>> {
    let key = INTERNAL_KEY.get()?;
    let (status, body) = local_request("GET", "/api/windows", key, None).await.ok()?;
    if status != 200 {
        return None;
    }
    let mut list: Vec<serde_json::Value> = serde_json::from_slice(&body).ok()?;
    for entry in &mut list {
        if let Some(fields) = entry.as_object_mut() {
            fields.insert("kind".into(), "window".into());
        }
    }
    Some(list)
}

/// The devices with app-window sessions in the window helper, as it last said.
#[derive(Default)]
struct Proxied {
    /// Goes up with every change made here, so an answer from before one is
    /// not taken for news.
    changes: u64,
    open: Vec<auth::Open>,
}

static PROXIED: std::sync::Mutex<Proxied> = std::sync::Mutex::new(Proxied { changes: 0, open: Vec::new() });

fn proxied() -> std::sync::MutexGuard<'static, Proxied> {
    PROXIED.lock().unwrap_or_else(|e| e.into_inner())
}

/// A device with sessions in the window helper, as that says it.
#[derive(Deserialize, serde::Serialize)]
struct HelperOwner {
    device: String,
    connected: bool,
}

impl Proxied {
    /// The window helper has started a session for this device.
    fn started(&mut self, device: &store::Device) {
        self.changes += 1;
        let Some(known) = self.open.iter_mut().find(|o| o.device_id == device.id) else {
            self.open.push(auth::Open {
                device_id: device.id.clone(),
                control: device.perms.control,
                unattended: device.perms.unattended,
                connected: false,
            });
            return;
        };
        // One of its windows may have more than another: go by the most.
        known.control |= device.perms.control;
        known.unattended |= device.perms.unattended;
    }

    fn ended(&mut self, gone: impl Fn(&str) -> bool) {
        self.changes += 1;
        self.open.retain(|o| !gone(&o.device_id));
    }

    /// Takes the window helper's answer, asked for when `changes` was `then`.
    fn heard(&mut self, then: u64, owners: &[HelperOwner]) {
        if self.changes != then {
            return;
        }
        self.open.retain_mut(|o| {
            let Some(owner) = owners.iter().find(|owner| owner.device == o.device_id) else { return false };
            o.connected = owner.connected;
            true
        });
    }
}

pub fn proxied_sessions() -> Vec<auth::Open> {
    proxied().open.clone()
}

/// Asks the window helper which devices still have sessions there. Nothing is
/// asked if none had.
pub async fn refresh_proxied() {
    let then = {
        let known = proxied();
        if known.open.is_empty() {
            return;
        }
        known.changes
    };
    let Some(key) = INTERNAL_KEY.get() else { return };
    let owners = match local_request_within("GET", "/api/owners", key, None, Some(Duration::from_secs(3))).await {
        Ok((200, body)) => serde_json::from_slice(&body).unwrap_or_default(),
        // Gone, and its sessions with it.
        Ok(_) => Vec::new(),
        Err(e) if e.is::<std::io::Error>() => Vec::new(),
        Err(_) => return, // busy: ask again later
    };
    proxied().heard(then, &owners);
}

/// Whether this device has a session streaming now, here or in the window
/// helper.
pub fn connected(device_id: &str) -> bool {
    let streaming = |open: &[auth::Open]| open.iter().any(|o| o.device_id == device_id && o.connected);
    streaming(&session::open_sessions()) || streaming(&proxied().open)
}

/// Whether this device has a session streaming, for what is only allowed
/// alongside one. Waits a moment for a session on its way: a viewer can ask
/// before this end has noticed that it is connected.
async fn session_open(device_id: &str) -> bool {
    for _ in 0..50 {
        if connected(device_id) {
            return true;
        }
        let in_helper = proxied().open.iter().any(|o| o.device_id == device_id);
        if !in_helper && !session::open_sessions().iter().any(|o| o.device_id == device_id) {
            return false;
        }
        if in_helper {
            refresh_proxied().await;
            if connected(device_id) {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// The person at the PC clicked Disconnect on this device's session bar: every
/// session of the device ends, and it is signed out.
pub fn person_disconnected(device_id: &str) {
    // Signed out first, so it can't start another session meanwhile.
    auth::turned_away(device_id);
    session::end_device(device_id, session::DISCONNECTED);
    if INTERNAL_KEY.get().is_some() {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let device = device_id.to_string();
            runtime.spawn(async move { end_proxied(Some(&device), None, session::DISCONNECTED).await });
        }
    }
}

/// Asks the window helper to end the window sessions of one device, or of
/// every device except one (a different device connected).
pub async fn end_proxied(device: Option<&str>, except: Option<&str>, why: &str) {
    match (device, except) {
        (Some(gone), _) => proxied().ended(|d| d == gone),
        (None, Some(keep)) => proxied().ended(|d| d != keep),
        (None, None) => proxied().ended(|_| true),
    }
    if let Some(key) = INTERNAL_KEY.get() {
        let body = serde_json::json!({ "device": device, "except": except, "why": why }).to_string();
        let _ = local_request("POST", "/api/end", key, Some(body.as_bytes())).await;
    }
}

/// The reason for ending a session, as the LocalSystem helper gave it: one of
/// the few there are.
fn known_reason(why: Option<&str>) -> &'static str {
    [session::DISCONNECTED, auth::CHANGED].into_iter().find(|known| why == Some(*known)).unwrap_or(auth::REMOVED)
}

/// In the window helper: which devices have sessions here, for the
/// LocalSystem helper.
async fn owners_internal(headers: HeaderMap) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    let mut owners: Vec<HelperOwner> = Vec::new();
    for open in session::open_sessions() {
        match owners.iter_mut().find(|o| o.device == open.device_id) {
            Some(known) => known.connected |= open.connected,
            None => owners.push(HelperOwner { device: open.device_id, connected: open.connected }),
        }
    }
    Json(owners).into_response()
}

/// Hands a window session to the window helper and passes its answer back.
async fn proxy_window_session(
    id: usize,
    offer: RTCSessionDescription,
    device: &store::Device,
    pass: auth::Pass,
    ice: Vec<rendezvous::IceServer>,
    quality: quality::Quality,
) -> Response {
    let Some(key) = INTERNAL_KEY.get() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "app windows are not available on this host").into_response();
    };
    audit::record(audit::Event::SessionStarted, &format!("\"{}\" ({}) asked for app window {id:#x}", device.name, device.id));
    if !pass.still_good() {
        return auth::unauthorised();
    }
    // One device at a time: this one's arrival ends any other's desktop sessions here.
    session::end_others(&device.id, "Another device connected to this PC.");
    let request = serde_json::json!({
        "id": id, "offer": offer, "name": device.name, "device": device.id, "control": device.perms.control, "ice": ice,
        "quality": quality.name(),
    });
    let body = match serde_json::to_vec(&request) {
        Ok(body) => body,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    match local_request("POST", "/api/session", key, Some(&body)).await {
        Ok((200, answer)) => {
            proxied().started(device);
            // Signed out while the window helper was setting it up: whatever
            // did that may have looked before there was a session to end.
            if !pass.still_good() {
                end_proxied(Some(&device.id), None, session::DISCONNECTED).await;
                return auth::unauthorised();
            }
            // The window helper runs the session; wait for its end, to log it
            // like a screen's.
            let (key, name, device_id) = (key.clone(), device.name.clone(), device.id.clone());
            tokio::spawn(async move {
                let body = serde_json::json!({ "device": device_id, "id": id }).to_string();
                let why = match local_request_within("POST", "/api/session-ended", &key, Some(body.as_bytes()), None).await {
                    Ok((200, why)) => String::from_utf8_lossy(&why).into_owned(),
                    Ok((404, _)) => return, // an older window helper: it can't say
                    _ => "The window helper stopped.".to_string(),
                };
                // Disconnect was clicked on the window helper's session bar;
                // what the device signed in with is kept here.
                if why == session::DISCONNECTED {
                    person_disconnected(&device_id);
                }
                refresh_proxied().await;
                audit::record(
                    audit::Event::SessionEnded,
                    &format!("\"{name}\" ({device_id}) app window {id:#x}: {}", why.trim_end_matches('.')),
                );
            });
            ([(header::CONTENT_TYPE, "application/json")], answer).into_response()
        }
        Ok((status, message)) => {
            (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY), message).into_response()
        }
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("app windows are not available right now (is someone signed in?): {e:#}"),
        )
            .into_response(),
    }
}

/// A minimal HTTP/1.1 request to the window helper on localhost. Returns the
/// status code and body.
async fn local_request(method: &str, path: &str, key: &str, body: Option<&[u8]>) -> anyhow::Result<(u16, Vec<u8>)> {
    // Starting a session waits for network candidates, so allow a while.
    local_request_within(method, path, key, body, Some(Duration::from_secs(20))).await
}

async fn local_request_within(
    method: &str,
    path: &str,
    key: &str,
    body: Option<&[u8]>,
    limit: Option<Duration>,
) -> anyhow::Result<(u16, Vec<u8>)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = body.unwrap_or_default();
    let exchange = async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", service::WINDOW_HELPER_PORT)).await?;
        let head = format!(
            "{method} {path} HTTP/1.1\r\nhost: 127.0.0.1\r\nx-owndesk-key: {key}\r\n\
             content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body).await?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        anyhow::Ok(raw)
    };
    let raw = match limit {
        Some(limit) => tokio::time::timeout(limit, exchange)
            .await
            .map_err(|_| anyhow!("the window helper did not answer in time"))??,
        None => exchange.await?,
    };
    parse_response(&raw)
}

/// Splits a raw HTTP/1.1 response into status code and body, undoing chunked
/// transfer encoding if it was used.
fn parse_response(raw: &[u8]) -> anyhow::Result<(u16, Vec<u8>)> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("incomplete response from the window helper"))?;
    let head = std::str::from_utf8(&raw[..split])?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| anyhow!("bad status line from the window helper"))?;
    let chunked = head.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.starts_with("transfer-encoding:") && line.contains("chunked")
    });
    let body = &raw[split + 4..];
    Ok((status, if chunked { dechunk(body)? } else { body.to_vec() }))
}

fn dechunk(mut data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| anyhow!("bad chunk header"))?;
        let size_text = std::str::from_utf8(&data[..line_end])?;
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if data.len() < size {
            bail!("truncated chunk");
        }
        out.extend_from_slice(&data[..size]);
        data = data[size..].strip_prefix(b"\r\n").unwrap_or(&data[size..]);
    }
}

#[derive(Deserialize)]
struct SessionRequest {
    /// Entry id from `/api/windows`.
    id: usize,
    /// "screen" or "window" (from the entry). Older viewers leave it out.
    #[serde(default)]
    kind: Option<String>,
    offer: RTCSessionDescription,
    /// Picture quality: "saver", "balanced" or "best". Older viewers leave
    /// it out, and a name this host doesn't know means Balanced.
    #[serde(default)]
    quality: Option<String>,
}

/// Starts a session for a signed-in device.
async fn start_session(
    auth::Authed(device): auth::Authed,
    pass: auth::Pass,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    axum::Extension(route): axum::Extension<tls::Route>,
    Json(request): Json<SessionRequest>,
) -> Response {
    // A device that came through the rendezvous server is on another network:
    // the video needs STUN to find a direct path, or the relay if there is none.
    let ice = if route == tls::Route::Rendezvous { rendezvous::ice_servers().await } else { Vec::new() };
    let quality = quality::Quality::from_request(request.quality.as_deref());
    // Under the service, an app window is streamed by the window helper.
    if mode() == Mode::Desktop && request.kind.as_deref() == Some("window") {
        return proxy_window_session(request.id, request.offer, &device, pass, ice, quality).await;
    }
    println!("session for \"{}\" from {}{}", device.name, peer.ip(), route.note());
    if mode() == Mode::Desktop {
        // One device at a time: end any other device's app windows too.
        end_proxied(None, Some(&device.id), "Another device connected to this PC.").await;
    }
    let owner = session::Owner {
        device_id: device.id,
        name: device.name,
        control: device.perms.control,
        audit: true,
        unattended: device.perms.unattended,
        pass: Some(pass),
    };
    begin(request.id, request.offer, owner, ice, quality).await
}

#[derive(Deserialize)]
struct InternalSessionRequest {
    id: usize,
    offer: RTCSessionDescription,
    /// The device's name and whether it may control, as checked by the
    /// LocalSystem helper.
    #[serde(default)]
    name: Option<String>,
    /// The device's id, so its windows are counted and ended together.
    #[serde(default)]
    device: Option<String>,
    #[serde(default = "yes")]
    control: bool,
    /// STUN and TURN servers, when the device came through the rendezvous server.
    #[serde(default)]
    ice: Vec<rendezvous::IceServer>,
    /// The viewer's picture quality, passed on.
    #[serde(default)]
    quality: Option<String>,
}

fn yes() -> bool {
    true
}

/// Starts a window session handed over by the LocalSystem helper.
async fn start_session_internal(headers: HeaderMap, Json(request): Json<InternalSessionRequest>) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    let name = store::clean_name(request.name.as_deref().unwrap_or("A remote device"));
    let device_id = store::clean_name(request.device.as_deref().unwrap_or("internal"));
    let owner = session::Owner { device_id, name, control: request.control, audit: false, unattended: false, pass: None };
    let quality = quality::Quality::from_request(request.quality.as_deref());
    begin(request.id, request.offer, owner, request.ice, quality).await
}

async fn begin(
    id: usize,
    offer: RTCSessionDescription,
    owner: session::Owner,
    ice: Vec<rendezvous::IceServer>,
    quality: quality::Quality,
) -> Response {
    let source = if mode() == Mode::Desktop {
        session::Source::Desktop(match id {
            0 => desktop::Screen::All,
            n => desktop::Screen::Monitor(n - 1),
        })
    } else {
        // Only allow windows we would have listed, not arbitrary handles.
        let known = tokio::task::spawn_blocking(capture::list_windows)
            .await
            .map(|list| list.iter().any(|w| w.id == id))
            .unwrap_or(false);
        if !known {
            return (StatusCode::NOT_FOUND, "that window is no longer open").into_response();
        }
        input::restore_if_minimised(id);
        session::Source::Window(id)
    };
    match session::create(source, offer, owner, ice, quality).await {
        Ok(answer) => Json(answer).into_response(),
        Err(e) if e.is::<session::TooMany>() => (StatusCode::TOO_MANY_REQUESTS, e.to_string()).into_response(),
        Err(e) if e.is::<session::SignedOut>() => auth::unauthorised(),
        Err(e) => {
            eprintln!("could not start session: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response()
        }
    }
}

#[derive(Deserialize, Default)]
struct EndRequest {
    /// End this device's sessions (it was revoked).
    #[serde(default)]
    device: Option<String>,
    /// End every device's sessions but this one's (it has just connected).
    #[serde(default)]
    except: Option<String>,
    /// What to tell the viewers.
    #[serde(default)]
    why: Option<String>,
}

/// Ends window sessions in the window helper, as asked by the LocalSystem
/// helper. With no body, ends them all.
async fn end_internal(headers: HeaderMap, body: axum::body::Bytes) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    let request: EndRequest = serde_json::from_slice(&body).unwrap_or_default();
    match (request.device, request.except) {
        (Some(device), _) => session::end_device(&device, known_reason(request.why.as_deref())),
        (None, Some(keep)) => session::end_others(&keep, "Another device connected to this PC."),
        (None, None) => session::end_all("This device was removed on the PC."),
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
struct BarRequest {
    name: String,
    control: bool,
}

/// Makes something that waits for a window's thread, both to make and to drop,
/// without holding up the threads that answer requests: one window that got
/// stuck would otherwise stop the whole window helper answering.
async fn off_runtime<T: Send + 'static>(make: impl FnOnce() -> Option<T> + Send + 'static) -> Option<DropElsewhere<T>> {
    // Wrapped on that thread, so it is dropped elsewhere even if the caller
    // has gone by the time it is ready.
    tokio::task::spawn_blocking(move || make().map(|made| DropElsewhere(Some(made)))).await.ok().flatten()
}

/// Drops what it holds on a thread of its own.
struct DropElsewhere<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> Drop for DropElsewhere<T> {
    fn drop(&mut self) {
        if let Some(held) = self.0.take() {
            let _ = std::thread::Builder::new().name("window-close".into()).spawn(move || drop(held));
        }
    }
}

/// In the window helper (the user's session): shows the session bar for as
/// long as the LocalSystem helper holds this request open. Answers
/// "disconnect" if the person clicks Disconnect. If the caller goes away, the
/// handler is dropped and the bar with it.
async fn session_bar_internal(headers: HeaderMap, Json(request): Json<BarRequest>) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    let (clicked_tx, clicked_rx) = tokio::sync::oneshot::channel::<()>();
    let name = store::clean_name(&request.name);
    let shown = off_runtime(move || {
        indicator::show(&name, request.control, Box::new(move || {
            let _ = clicked_tx.send(());
        }))
    });
    let Some(_bar) = shown.await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "could not show the session bar").into_response();
    };
    match clicked_rx.await {
        Ok(()) => "disconnect".into_response(),
        Err(_) => "closed".into_response(),
    }
}

#[derive(Deserialize)]
struct EndedRequest {
    device: String,
    id: usize,
}

/// In the window helper: answers once the app-window session of `device`
/// showing window `id` has ended, with the reason, for the LocalSystem
/// helper's audit record.
async fn session_ended_internal(headers: HeaderMap, Json(request): Json<EndedRequest>) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    let device = store::clean_name(&request.device);
    session::window_session_ended(&device, request.id).await.into_response()
}

/// In the window helper (the user's session): covers the screens for privacy
/// mode for as long as the LocalSystem helper holds this request open. If the
/// caller goes away, the handler is dropped and the cover with it.
async fn privacy_cover_internal(headers: HeaderMap) -> Response {
    if !authorised(&headers) {
        return denied();
    }
    let Some(_cover) = off_runtime(privacy::cover).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "could not cover the screens").into_response();
    };
    std::future::pending::<Response>().await
}

/// Covers the PC's screens for privacy mode until the returned value is
/// dropped. Like the session bar, the cover belongs to the signed-in user's
/// session: under the service, the window helper shows it.
pub fn show_privacy_cover(runtime: &tokio::runtime::Handle) -> Option<Box<dyn Send>> {
    if let Some(key) = INTERNAL_KEY.get() {
        let key = key.clone();
        let task = runtime.spawn(async move {
            // The request stays open for as long as the cover shows. If it
            // comes back (nobody is signed in yet, the window helper
            // restarted), ask again for as long as privacy mode is wanted.
            loop {
                let _ = local_request_within("POST", "/api/privacy-cover", &key, None, None).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        return Some(Box::new(AbortOnDrop(task)));
    }
    privacy::cover().map(|cover| Box::new(cover) as Box<dyn Send>)
}

/// Stops a background task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Shows the person at the PC that `owner` is connected, with a Disconnect
/// button that calls `on_disconnect`. Hidden when the returned value is dropped.
pub fn show_session_bar(owner: &session::Owner, on_disconnect: Box<dyn FnOnce() + Send>) -> Option<Box<dyn Send>> {
    if let Some(key) = INTERNAL_KEY.get() {
        // The LocalSystem helper must not put windows on the user's desktop
        // itself; the window helper, running as the user, does it.
        let body = serde_json::json!({ "name": owner.name, "control": owner.control }).to_string();
        let key = key.clone();
        let who = owner.name.clone();
        let task = tokio::spawn(async move {
            // The request stays open for as long as the bar shows. If it comes
            // back any other way than "disconnect" (the bar could not be
            // shown, nobody is signed in yet, the window helper restarted),
            // the session is on screen with nothing saying so: keep trying
            // for as long as it lasts, and say so once in the audit trail.
            let mut noted = false;
            loop {
                match local_request_within("POST", "/api/session-bar", &key, Some(body.as_bytes()), None).await {
                    Ok((200, reply)) if reply == b"disconnect" => {
                        audit::record(audit::Event::SessionEnded, "the person at the PC clicked Disconnect");
                        on_disconnect();
                        return;
                    }
                    _ if !noted => {
                        noted = true;
                        audit::record(
                            audit::Event::Changed,
                            &format!("the session bar for \"{who}\" is not showing (nobody signed in, or it could not be drawn); trying again until it does"),
                        );
                    }
                    _ => {}
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        });
        return Some(Box::new(AbortOnDrop(task)));
    }
    let on_disconnect = Box::new(move || {
        audit::record(audit::Event::SessionEnded, "the person at the PC clicked Disconnect");
        on_disconnect();
    });
    let bar = indicator::show(&owner.name, owner.control, on_disconnect).map(|bar| Box::new(bar) as Box<dyn Send>);
    if bar.is_none() {
        audit::record(audit::Event::Changed, &format!("the session bar for \"{}\" could not be shown", owner.name));
    }
    bar
}

/// How this PC can be woken from sleep, for paired devices (see wake.rs).
pub fn wake_addresses() -> Vec<wol::WakeAddress> {
    wake::addresses()
}

/// Best guess at this PC's LAN address, for printing a URL. Nothing is sent:
/// "connecting" a UDP socket only asks Windows which interface it would use.
fn lan_address() -> Option<String> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

/// This PC's Tailscale address (in 100.64.0.0/10), if Tailscale is running.
/// The LocalSystem helper asks this once a minute, so only the Tailscale in
/// Program Files is ever run (see `tailcert::tailscale`).
/// Reaching the host over Tailscale is how it works beyond the local network:
/// both devices join the same tailnet and the viewer uses this address. WebRTC
/// already offers the Tailscale interface as a connection candidate, so no
/// relay server is needed.
fn tailscale_address() -> Option<String> {
    let output = std::process::Command::new(tailcert::tailscale()?).args(["ip", "-4"]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let ip = String::from_utf8_lossy(&output.stdout).trim().lines().next()?.trim().to_string();
    (!ip.is_empty()).then_some(ip)
}

fn main() -> anyhow::Result<()> {
    // Before anything opens the machine-wide data folder.
    store::set_guard(folder::guard);
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        // Administrator commands and the service entry point. These must run
        // without the web server, so they are handled before anything else.
        Some("install-service") => {
            service::install()?;
            println!("OwnDesk service installed and started.");
            println!();
            println!("  Next, pair a device (in this administrator terminal):");
            println!("    owndesk pair --unattended   for your own phone or laptop");
            println!("    owndesk pair                for a device that must be allowed each time");
            println!();
            println!("  Paired devices with unattended access see the desktop, including the");
            println!("  lock screen, and can sign in by typing their own password there.");
            return Ok(());
        }
        Some("uninstall-service") => {
            // The company lock keeps the host for IT: removing it needs the
            // admin PIN first, as turning it off does in the app.
            if !lock::open() {
                anyhow::bail!(
                    "This PC is locked by your IT team, so its host can't be removed. \
                     Unlock it in the OwnDesk app (This PC > Company lock) with the admin PIN, \
                     then run this again within 5 minutes."
                );
            }
            service::uninstall()?;
            println!("OwnDesk service stopped and removed.");
            return Ok(());
        }
        Some("service") => {
            // Launched by the Service Control Manager.
            return service::run();
        }
        Some("pair" | "devices" | "revoke" | "set" | "rendezvous" | "discovery" | "tailscale-cert" | "status") => return admin::run(&args),
        // Run by the OwnDesk app, with administrator approval ("This PC").
        Some("app-do") => return appctl::run(&args),
        // For testing: `owndesk audio-test [pid]` captures 3 seconds of the
        // PC's sound (or one program's) and says how much came through.
        Some("audio-test") => {
            let target = match args.get(1).and_then(|p| p.parse().ok()) {
                Some(pid) => audio::Target::Process(pid),
                None => audio::Target::Everything,
            };
            let (capture, mut packets) = audio::start(target)?;
            let until = std::time::Instant::now() + Duration::from_secs(3);
            let (mut count, mut bytes, mut loud) = (0, 0, 0);
            while std::time::Instant::now() < until {
                while let Ok(packet) = packets.try_recv() {
                    count += 1;
                    bytes += packet.len();
                    loud += usize::from(packet.len() > 20); // silence encodes very small
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(capture);
            println!("{target:?}: {count} packets, {bytes} bytes, {loud} with sound");
            return Ok(());
        }
        Some("help" | "--help" | "-h" | "/?") => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => {}
    }

    // Serving modes run on a Tokio runtime.
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(args))
}

const USAGE: &str = "\
owndesk                  stream one app window (pick it in the viewer)
owndesk desktop [port]   stream the whole desktop, including the lock screen
owndesk pair [--unattended] [--view-only] [--minutes N] [--port P] [--address IP]
                           show a QR code to pair a new device
owndesk devices          list paired devices
owndesk revoke <device>  remove a device (its session ends at once)
owndesk set <device> unattended=on|off control=on|off clipboard=on|off files=on|off browse=on|off
owndesk rendezvous       show whether this PC can be reached away from home
owndesk rendezvous set <address> <key>   use your rendezvous server
owndesk rendezvous off   stop using it
owndesk discovery        show whether devices searching this network find this PC
owndesk discovery on|off let them find it (the default), or not
owndesk status           the service, its addresses, paired devices and settings at a glance
owndesk tailscale-cert   show whether browsers get a trusted certificate over Tailscale
owndesk tailscale-cert on|off   get one from Tailscale (makes the PC's Tailscale name public), or stop
owndesk install-service  install the service (administrator)
owndesk uninstall-service

In an administrator terminal, pair/devices/revoke/set/rendezvous/discovery/tailscale-cert manage the service;
otherwise they manage OwnDesk running as you.";

async fn serve(args: Vec<String>) -> anyhow::Result<()> {
    input::init_dpi_awareness();

    // Args: `owndesk` (window mode), `owndesk <port>`,
    // `owndesk desktop [port] [internal key]`, and — started by the service as
    // the signed-in user — `owndesk window-helper <port> <internal key>`.
    let (mode, port_arg, local_only) = match args.first().map(String::as_str) {
        Some("desktop") => (Mode::Desktop, args.get(1), false),
        Some("window-helper") => (Mode::Windows, args.get(1), true),
        _ => (Mode::Windows, args.first(), false),
    };
    if local_only {
        // The window helper takes the internal key, and is reached only
        // through the LocalSystem helper on this PC.
        let Some(key) = internal_key(args.get(2)) else {
            bail!("window-helper needs a port and an internal key");
        };
        let _ = HELPER_KEY.set(key);
    } else if mode == Mode::Desktop {
        if let Some(key) = internal_key(args.get(2)) {
            let _ = INTERNAL_KEY.set(key);
            // Started by the service: share the machine-wide data folder.
            store::use_machine_wide();
        }
    }
    let _ = MODE.set(mode);
    if INTERNAL_KEY.get().is_none() {
        // Put back any windows a crashed run left fitted to a phone. (The
        // LocalSystem helper never fits windows; its window helper does.)
        let _ = tokio::task::spawn_blocking(appwin::restore_all).await;
    }
    if mode == Mode::Desktop {
        // The full-desktop helper runs with no console; log any panic so a crash
        // on the secure desktop leaves a trace.
        std::panic::set_hook(Box::new(|info| desktop::hlog(&format!("HELPER PANIC: {info}"))));
    }
    let port = port_arg.and_then(|arg| arg.parse::<u16>().ok()).unwrap_or(DEFAULT_PORT);

    if local_only {
        // The window helper: plain HTTP, localhost only, internal key.
        let app = Router::new()
            .route("/api/windows", get(windows_internal))
            .route("/api/apps", get(apps_internal))
            .route("/api/app-icons", post(icons_internal))
            .route("/api/launch", post(launch_internal))
            .route("/api/session", post(start_session_internal))
            .route("/api/end", post(end_internal))
            .route("/api/owners", get(owners_internal))
            .route("/api/session-bar", post(session_bar_internal))
            .route("/api/session-ended", post(session_ended_internal))
            .route("/api/privacy-cover", post(privacy_cover_internal));
        let app = transfer_routes(app, transfer_internal);
        let app = fs_routes(app, fs_internal);
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
        axum::serve(listener, app).await?; // no console to print to
        return Ok(());
    }

    let identity = tls::identity()?;
    let _ = auth::FINGERPRINT.set(identity.fingerprint.clone());
    auth::watch_revocations();
    if INTERNAL_KEY.get().is_some() {
        // Under the service: keep the status the app's "This PC" page shows.
        tokio::spawn(appctl::publish_status(identity.fingerprint_hex(), port));
    }
    // Devices searching the local network for hosts get an answer.
    tokio::spawn(discovery::serve(port));
    // A certificate browsers trust, at the Tailscale name, if turned on.
    tokio::spawn(tailcert::keep_current());

    let app = Router::new()
        .route("/", get(index))
        .route("/api/hello", get(auth::hello))
        .route("/api/pair", post(auth::pair))
        .route("/api/challenge", get(auth::challenge))
        .route("/api/auth", post(auth::sign_in))
        .route("/api/windows", get(windows))
        .route("/api/apps", get(apps))
        .route("/api/app-icons", post(icons))
        .route("/api/launch", post(launch))
        .route("/api/session", post(start_session))
        .route("/api/wake", post(wake::wake))
        .route(auth::DOWNLOAD_PATH, get(download))
        .layer(axum::extract::DefaultBodyLimit::max(256 * 1024));
    let app = transfer_routes(app, transfer_api);
    let app = fs_routes(app, fs_api);
    let app = web_app_routes(app);

    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port))).await?;

    // Under the service there is no console to print to.
    if INTERNAL_KEY.get().is_none() {
        let what = match mode {
            Mode::Windows => "one app window",
            Mode::Desktop => "the whole desktop (including the lock screen)",
        };
        println!("OwnDesk host is running ({what}).");
        println!("  Data folder: {}", store::data_dir().display());
        println!("  Host fingerprint: {}", identity.fingerprint_hex());
        let devices = store::load_devices();
        println!("  Paired devices: {}", devices.len());
        match rendezvous::load() {
            Some(server) => println!("  Accepting connections from this network, Tailscale, and through {}.", server.url),
            None => println!("  Accepting connections from this network and Tailscale only."),
        }
        if tailcert::wanted() {
            match tailcert::stored() {
                Some(info) => println!("  In a browser over Tailscale (no certificate warning): {}", info.address(port)),
                None => println!("  HTTPS for browsers over Tailscale is on, but there is no certificate yet (see `owndesk tailscale-cert`)."),
            }
        }
        println!();
        // A fresh pairing code each start, so a new device can be added at once.
        let perms = store::Perms { control: true, clipboard: true, files: true, unattended: false, browse: false };
        let code = store::new_pairing(perms, 10)?;
        admin::print_pairing(&code, perms, 10, port, None)?;
        println!();
        if !devices.is_empty() {
            println!("  Already paired? Just open the app (or https://<this-pc>:{port}/ in the device's browser).");
        }
        println!("  Press Ctrl+C to stop.");
    }

    tls::serve(listener, &identity, app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_web_app_manifest_is_valid_and_its_icons_are_served() {
        let manifest: serde_json::Value = serde_json::from_str(MANIFEST).unwrap();
        for icon in manifest["icons"].as_array().unwrap() {
            let src = icon["src"].as_str().unwrap();
            let (_, bytes) = ICONS.iter().find(|(path, _)| *path == src).expect("every icon in the manifest is served");
            assert!(bytes.starts_with(b"\x89PNG"));
        }
        assert!(VIEWER_HTML.contains("href=\"/viewer.webmanifest\""));
    }

    #[test]
    fn window_sessions_count_only_while_the_window_helper_has_them() {
        let device = |control| store::Device {
            id: "dev".into(),
            name: "Phone".into(),
            public_key: String::new(),
            perms: store::Perms { control, ..Default::default() },
            paired: 0,
            last_seen: None,
            last_ip: None,
        };
        let says = |connected| [HelperOwner { device: "dev".into(), connected }];
        let mut known = Proxied::default();
        known.started(&device(false));
        assert!(!known.open[0].connected); // on its way
        known.heard(known.changes, &says(true));
        assert!(known.open[0].connected);
        // A second window, opened when the device could do more.
        known.started(&device(true));
        assert_eq!((known.open.len(), known.open[0].control), (1, true));
        // An answer from before the second window is out of date.
        known.heard(known.changes - 1, &[]);
        assert_eq!(known.open.len(), 1);
        // Closed over there: nothing is left to share files alongside.
        known.heard(known.changes, &[]);
        assert!(known.open.is_empty());
        known.started(&device(true));
        known.ended(|id| id == "dev");
        assert!(known.open.is_empty());
    }

    #[test]
    fn the_reason_for_an_end_is_one_of_ours() {
        assert_eq!(known_reason(Some(session::DISCONNECTED)), session::DISCONNECTED);
        assert_eq!(known_reason(Some(auth::CHANGED)), auth::CHANGED);
        assert_eq!(known_reason(Some("anything else")), auth::REMOVED);
        assert_eq!(known_reason(None), auth::REMOVED);
    }

    #[test]
    fn parses_a_plain_response() {
        let raw = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 7\r\n\r\n[1,2,3]";
        let (status, body) = parse_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"[1,2,3]");
    }

    #[test]
    fn parses_a_chunked_response() {
        let raw = b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nthat \r\nE;ext=1\r\nwindow is gone\r\n0\r\n\r\n";
        let (status, body) = parse_response(raw).unwrap();
        assert_eq!(status, 404);
        assert_eq!(body, b"that window is gone");
    }

    #[test]
    fn rejects_a_cut_off_response() {
        assert!(parse_response(b"HTTP/1.1 200 OK\r\ncontent-le").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nA\r\nshort").is_err());
    }

    #[test]
    fn screens_are_listed_with_all_first_when_several() {
        let monitor = |left, primary| desktop::Monitor {
            name: format!(r"\\.\DISPLAY{left}"),
            rect: desktop::Rect { left, top: 0, width: 100, height: 50 },
            primary,
        };
        let entries = screen_list(vec![monitor(-100, false), monitor(0, true)]);
        let ids: Vec<_> = entries.iter().map(|e| e["id"].as_u64().unwrap()).collect();
        assert_eq!(ids, [0, 1, 2]);
        assert!(entries.iter().all(|e| e["kind"] == "screen"));
        assert_eq!(entries[2]["title"], "Screen 2 (main)");
        assert!(entries[0]["process"].as_str().unwrap().contains("200×50"));
        // One monitor: no "all" entry.
        assert_eq!(screen_list(vec![monitor(0, true)]).len(), 1);
    }
}
