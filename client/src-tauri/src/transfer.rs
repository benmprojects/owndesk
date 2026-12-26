//! Clipboard sync and file transfer with a host (Phase 6). Everything goes over
//! the pinned HTTPS connection; the host allows it only while this device has
//! a session open, and only with the clipboard or files permission.
//!
//! Clipboard: one watcher per host, however many of its windows are open. It
//! waits on the host for the PC's clipboard to change and copies text (and, on
//! Windows, pictures) here; copied files are offered to the viewer. On Windows
//! it also sends what is copied here to the PC. On Android, sending is the
//! "Paste to PC" button, because Android shows a notice whenever an app reads
//! the clipboard.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter};

use crate::{fail, net, session, set_session, sign_in_to, store};

/// The size of each piece of a file sent or fetched (the host's limit).
pub(crate) const CHUNK: usize = 4 << 20;

/// What the host said: status and body.
pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
}

impl Answer {
    pub(crate) fn json(&self) -> Result<Value, String> {
        serde_json::from_slice(&self.body).map_err(|e| fail(0, format!("the PC sent an unexpected reply: {e}")))
    }

    pub(crate) fn ok(self) -> Result<Answer, String> {
        if self.status == 200 { Ok(self) } else { Err(fail(self.status, String::from_utf8_lossy(&self.body).trim())) }
    }
}

/// One call to the host, signed in (again, once, if the session lapsed).
pub(crate) async fn call(host_id: &str, method: &str, path: &str, body: Vec<u8>, kind: Option<&str>, limit: Duration) -> Result<Answer, String> {
    let host = store::find_host(host_id).map_err(crate::err0)?;
    for attempt in 0..2 {
        if session(&host.id).is_none() {
            sign_in_to(&host).await?;
        }
        let (token, address) = session(&host.id).ok_or_else(|| fail(401, "not signed in"))?;
        let reply = net::request_raw(&address, host.port, &host.id, method, path, Some(&token), body.clone(), kind, limit)
            .await
            .map_err(crate::err0)?;
        if reply.status == 401 && attempt == 0 {
            set_session(&host.id, None);
            continue;
        }
        return Ok(Answer { status: reply.status, body: reply.body });
    }
    Err(fail(401, "the PC would not accept this device"))
}

pub(crate) async fn call_json(host_id: &str, method: &str, path: &str, body: Value) -> Result<Value, String> {
    let body = serde_json::to_vec(&body).unwrap_or_default();
    call(host_id, method, path, body, Some("application/json"), Duration::from_secs(30)).await?.ok()?.json()
}

// ── Clipboard ────────────────────────────────────────────────────────────────

struct Watch {
    users: u32,
    stop: Arc<AtomicBool>,
}

static WATCHES: Mutex<Option<HashMap<String, Watch>>> = Mutex::new(None);

/// A copy made here that its program marked private (a password manager, say),
/// by host: it is not sent when it is copied, only when the person pastes it
/// into that host's window (`clip_paste`). The value is the local clipboard's
/// sequence number then (Windows; elsewhere 0).
static HELD: Mutex<Option<HashMap<String, u32>>> = Mutex::new(None);

fn held(host_id: &str) -> Option<u32> {
    HELD.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(host_id).copied()
}

/// Holds back a private copy for this host, and tells its windows.
#[cfg(any(windows, target_os = "linux"))]
fn hold(app: &AppHandle, host_id: &str, seq: u32) {
    HELD.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(host_id.to_string(), seq);
    let _ = app.emit("clip", json!({ "hostId": host_id, "kind": "held" }));
}

/// Something newer was copied, here or on the PC: that is what a paste means now.
fn let_go(app: &AppHandle, host_id: &str) {
    if HELD.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|h| h.remove(host_id)).is_some() {
        let _ = app.emit("clip", json!({ "hostId": host_id, "kind": "unheld" }));
    }
}

/// Starts syncing the clipboard with a host (each viewer window calls this;
/// one watcher runs per host). True if a private copy is being held back.
#[tauri::command]
pub fn clip_watch(app: AppHandle, host_id: String) -> bool {
    let holding = held(&host_id).is_some();
    let mut guard = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
    let watches = guard.get_or_insert_with(HashMap::new);
    if let Some(watch) = watches.get_mut(&host_id) {
        if !watch.stop.load(Ordering::SeqCst) {
            watch.users += 1;
            return holding;
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    watches.insert(host_id.clone(), Watch { users: 1, stop: Arc::clone(&stop) });
    tauri::async_runtime::spawn(watch(app, host_id, stop));
    holding
}

/// A viewer window stopped (the last one stops the watcher).
#[tauri::command]
pub fn clip_unwatch(host_id: String) {
    let mut guard = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(watch) = guard.as_mut().and_then(|w| w.get_mut(&host_id)) {
        watch.users = watch.users.saturating_sub(1);
        if watch.users == 0 {
            watch.stop.store(true, Ordering::SeqCst);
        }
    }
}

async fn watch(app: AppHandle, host_id: String, stop: Arc<AtomicBool>) {
    #[cfg(any(windows, target_os = "linux"))]
    let local = tauri::async_runtime::spawn(send_local_copies(app.clone(), host_id.clone(), Arc::clone(&stop)));
    let mut seq = match call(&host_id, "GET", "/api/clipboard", Vec::new(), None, Duration::from_secs(15)).await.and_then(Answer::ok) {
        Ok(answer) => answer.json().ok().and_then(|v| v["seq"].as_u64()).unwrap_or(0),
        Err(e) => {
            let _ = app.emit("clip", json!({ "hostId": host_id, "kind": "error", "why": e }));
            stop.store(true, Ordering::SeqCst);
            return;
        }
    };
    while !stop.load(Ordering::SeqCst) {
        let path = format!("/api/clipboard?since={seq}");
        match call(&host_id, "GET", &path, Vec::new(), None, Duration::from_secs(45)).await {
            Ok(answer) if answer.status == 200 => {
                let Ok(change) = answer.json() else { continue };
                let new = change["seq"].as_u64().unwrap_or(seq);
                if new == seq {
                    continue; // nothing changed; ask again
                }
                seq = new;
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                apply(&app, &host_id, &change).await;
            }
            // The session ended, or this device isn't allowed: stop.
            Ok(answer) if matches!(answer.status, 401 | 403 | 404 | 409) => break,
            _ => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }
    stop.store(true, Ordering::SeqCst);
    #[cfg(any(windows, target_os = "linux"))]
    let _ = local.await;
    let_go(&app, &host_id);
}

/// What last crossed between the PC and here (a hash), either way. Something
/// identical isn't passed on again: when both ends share one clipboard (the
/// app connected to its own PC), a copy would otherwise bounce for ever.
static LAST_CROSSED: Mutex<Option<u64>> = Mutex::new(None);

fn hash_of(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// Records `bytes` as crossing; false if they are what last crossed.
fn crossing(bytes: &[u8]) -> bool {
    let hash = hash_of(bytes);
    let mut last = LAST_CROSSED.lock().unwrap_or_else(|e| e.into_inner());
    if *last == Some(hash) {
        return false;
    }
    *last = Some(hash);
    true
}

/// Puts what was copied on the PC on this device's clipboard.
async fn apply(app: &AppHandle, host_id: &str, change: &Value) {
    let seq = change["seq"].as_u64().unwrap_or(0);
    let kind = change["kind"].as_str().unwrap_or("");
    if matches!(kind, "text" | "image" | "files" | "private") {
        let_go(app, host_id); // what was copied last is on the PC
    }
    match kind {
        "text" => {
            let text = change["text"].as_str().unwrap_or("").to_string();
            if crossing(text.as_bytes()) && set_local_text(app, &text).is_ok() {
                let _ = app.emit("clip", json!({ "hostId": host_id, "kind": "text" }));
            }
        }
        "image" => {
            #[cfg(windows)]
            {
                let path = format!("/api/clipboard/image?seq={seq}");
                if let Ok(answer) = call(host_id, "GET", &path, Vec::new(), None, Duration::from_secs(60)).await.and_then(Answer::ok) {
                    let png = answer.body;
                    if !crossing(&png) {
                        return;
                    }
                    let done = tokio::task::spawn_blocking(move || {
                        let result = crate::clipwin::write_image(&png);
                        local_own();
                        result
                    })
                    .await;
                    if matches!(done, Ok(Ok(()))) {
                        let _ = app.emit("clip", json!({ "hostId": host_id, "kind": "image" }));
                    }
                }
            }
            #[cfg(not(windows))]
            let _ = app.emit("clip", json!({ "hostId": host_id, "kind": "image-skipped" }));
        }
        "files" => {
            // The same files offered again (names and sizes): don't ask again.
            if !crossing(change["files"].to_string().as_bytes()) {
                return;
            }
            let _ = app.emit(
                "pc-files",
                json!({ "hostId": host_id, "seq": seq, "files": change["files"], "folders": change["folders"] }),
            );
        }
        // Marked private there, and left there unless the person asks.
        "private" => {
            let _ = app.emit("clip", json!({ "hostId": host_id, "kind": "private", "seq": seq, "fetch": change["fetch"] }));
        }
        _ => {}
    }
}

/// The local clipboard's sequence number after this app last set it, so that
/// copy isn't sent back to the PC.
#[cfg(windows)]
static LOCAL_OWN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(windows)]
fn local_own() {
    LOCAL_OWN.store(crate::clipwin::sequence(), Ordering::SeqCst);
}

fn set_local_text(_app: &AppHandle, text: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        let result = crate::clipwin::write_text(text).map_err(|e| e.to_string());
        local_own();
        result
    }
    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        use tauri_plugin_clipboard_manager::ClipboardExt;
        _app.clipboard().write_text(text.to_string()).map_err(|e| e.to_string())
    }
    #[cfg(not(any(windows, target_os = "android", target_os = "linux")))]
    {
        let _ = text;
        Err("no clipboard here".into())
    }
}

/// Like `set_local_text`, marked private here too where that can be done.
fn set_local_private(_app: &AppHandle, text: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        let result = crate::clipwin::write_private(text).map_err(|e| e.to_string());
        local_own();
        result
    }
    #[cfg(target_os = "android")]
    {
        crate::keystore::copy_private(text).map_err(|e| format!("{e:#}"))
    }
    #[cfg(not(any(windows, target_os = "android")))]
    set_local_text(_app, text)
}

/// How KeePassXC and other password managers on Linux mark what they copy
/// (KDE's convention, used beyond KDE).
#[cfg(target_os = "linux")]
const MARK: &str = "x-kde-passwordManagerHint";

/// Linux: whether what is on the clipboard is marked private. When that can't
/// be told it counts as private, so a password isn't sent by mistake.
#[cfg(target_os = "linux")]
async fn marked_private() -> bool {
    tokio::task::spawn_blocking(|| look_for_mark().unwrap_or(true)).await.unwrap_or(true)
}

/// Looks where the text itself is read (the clipboard plugin's order): Wayland's
/// data control where the desktop has it, else X11, which a Wayland desktop
/// without it passes its clipboard on to, marks included.
#[cfg(target_os = "linux")]
fn look_for_mark() -> anyhow::Result<bool> {
    use wl_clipboard_rs::paste::{ClipboardType, Error, Seat, get_mime_types};
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        match get_mime_types(ClipboardType::Regular, Seat::Unspecified) {
            Ok(kinds) => return Ok(kinds.contains(MARK)),
            Err(Error::ClipboardEmpty | Error::NoMimeType) => return Ok(false),
            Err(_) => {} // not on this desktop
        }
    }
    x11_mark()
}

#[cfg(target_os = "linux")]
fn x11_mark() -> anyhow::Result<bool> {
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, CreateWindowAux, WindowClass};
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots.get(screen).ok_or_else(|| anyhow::anyhow!("the X11 screen was not found"))?.root;
    let atom = |name: &str| -> anyhow::Result<u32> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
    let (clipboard, targets, mark, answer) = (atom("CLIPBOARD")?, atom("TARGETS")?, atom(MARK)?, atom("OWNDESK_TARGETS")?);
    let window = conn.generate_id()?;
    conn.create_window(0, window, root, -10, -10, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new())?;
    conn.convert_selection(window, clipboard, targets, answer, x11rb::CURRENT_TIME)?;
    conn.flush()?;
    let start = std::time::Instant::now();
    // The window goes with the connection.
    while start.elapsed() < Duration::from_secs(2) {
        let Some(event) = conn.poll_for_event()? else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        if let Event::SelectionNotify(notify) = event {
            if notify.property == x11rb::NONE {
                return Ok(false); // nothing there, or a program that lists no kinds
            }
            let kinds = conn.get_property(true, window, answer, AtomEnum::ANY, 0, 1024)?.reply()?;
            return Ok(kinds.value32().is_some_and(|mut kinds| kinds.any(|kind| kind == mark)));
        }
    }
    anyhow::bail!("the program that copied it did not answer")
}

/// Linux: sends text copied here to the PC, as it is copied. (Text only:
/// pictures and files are not read from a Linux clipboard yet.) The desktop
/// gives no notice of a copy, so the clipboard is looked at twice a second.
#[cfg(target_os = "linux")]
async fn send_local_copies(app: AppHandle, host_id: String, stop: Arc<AtomicBool>) {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    const MAX_TEXT: usize = 1_000_000;
    let read = |app: &AppHandle| app.clipboard().read_text().unwrap_or_default();
    let mut last = read(&app);
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = read(&app);
        if now == last {
            continue;
        }
        // Looked at again after asking, so the answer is about this copy.
        if !now.is_empty() && marked_private().await {
            if read(&app) == now {
                last = now;
                hold(&app, &host_id, 0);
            }
            continue;
        }
        if read(&app) != now {
            continue;
        }
        last = now.clone();
        let_go(&app, &host_id);
        // Nothing, too much, or the PC's own copy that `apply` put here.
        if now.is_empty() || now.chars().count() > MAX_TEXT || !crossing(now.as_bytes()) {
            continue;
        }
        match call_json(&host_id, "POST", "/api/clipboard", json!({ "text": now })).await {
            Ok(_) => {
                let _ = app.emit("clip", json!({ "hostId": host_id, "kind": "sent", "what": "text" }));
            }
            // A view-only device can't change the PC's clipboard: stop trying.
            Err(e) if e.starts_with("403") => break,
            Err(e) => {
                let _ = app.emit("clip", json!({ "hostId": host_id, "kind": "error", "why": e }));
            }
        }
    }
}

/// Windows: sends what is copied here to the PC, as it is copied.
#[cfg(windows)]
async fn send_local_copies(app: AppHandle, host_id: String, stop: Arc<AtomicBool>) {
    use crate::clipwin::{self, Content};
    let mut last = clipwin::sequence();
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let now = clipwin::sequence();
        if now == last {
            continue;
        }
        last = now;
        if now == LOCAL_OWN.load(Ordering::SeqCst) {
            let_go(&app, &host_id);
            continue; // the PC's own copy, put here by `apply`
        }
        // Let the program copying finish before reading.
        let Ok((settled, Ok(content))) = tokio::task::spawn_blocking(|| (clipwin::settled(), clipwin::read())).await else { continue };
        last = settled;
        if settled == LOCAL_OWN.load(Ordering::SeqCst) {
            continue;
        }
        if let Content::Private { text } = content {
            if text {
                hold(&app, &host_id, settled);
            } else {
                let_go(&app, &host_id); // a private picture: it just stays here
            }
            continue;
        }
        let_go(&app, &host_id);
        let sent = match content {
            Content::Text(text) if text.chars().count() <= clipwin::MAX_TEXT => {
                if !crossing(text.as_bytes()) {
                    continue;
                }
                call_json(&host_id, "POST", "/api/clipboard", json!({ "text": text })).await.map(|_| "text")
            }
            Content::Image(png) if crossing(&png) => call(&host_id, "POST", "/api/clipboard/image", png, Some("image/png"), Duration::from_secs(60))
                .await
                .and_then(Answer::ok)
                .map(|_| "image"),
            _ => continue, // files are sent by dragging them onto the window
        };
        match sent {
            Ok(kind) => {
                let _ = app.emit("clip", json!({ "hostId": host_id, "kind": "sent", "what": kind }));
            }
            // A view-only device can't change the PC's clipboard: stop trying.
            Err(e) if e.starts_with("403") => break,
            Err(e) => {
                let _ = app.emit("clip", json!({ "hostId": host_id, "kind": "error", "why": e }));
            }
        }
    }
}

/// Sends this device's clipboard text to the PC (the phone's "Paste to PC").
#[tauri::command]
pub async fn clip_send(app: AppHandle, host_id: String) -> Result<Value, String> {
    let text = read_local_text(&app)?;
    if text.is_empty() {
        return Err(fail(0, "there is no copied text on this device"));
    }
    // Android's own mark for passwords; the PC then treats it as one too.
    #[cfg(target_os = "android")]
    let private = crate::keystore::copied_private().unwrap_or(false);
    #[cfg(not(target_os = "android"))]
    let private = false;
    call_json(&host_id, "POST", "/api/clipboard", json!({ "text": text, "private": private })).await?;
    Ok(json!({ "chars": text.chars().count() }))
}

/// The person pasted into a host's window while a private copy was held back
/// for it: sends it now, marked private. False if there is nothing to send
/// any more (something else was copied since), so the paste is an ordinary one.
#[tauri::command]
pub async fn clip_paste(app: AppHandle, host_id: String) -> Result<bool, String> {
    let Some(_seq) = held(&host_id) else { return Ok(false) };
    #[cfg(windows)]
    let text = tokio::task::spawn_blocking(move || crate::clipwin::read_private(_seq)).await.map_err(|e| fail(0, e))?.map_err(crate::err0)?;
    #[cfg(target_os = "linux")]
    let text = if marked_private().await { read_local_text(&app).ok().filter(|t| !t.is_empty()) } else { None };
    #[cfg(not(any(windows, target_os = "linux")))]
    let text: Option<String> = None;
    let Some(text) = text else {
        let_go(&app, &host_id);
        return Ok(false);
    };
    crossing(text.as_bytes());
    call_json(&host_id, "POST", "/api/clipboard", json!({ "text": text, "private": true })).await?;
    Ok(true)
}

/// Copies here the text the PC marked private, because the person asked.
#[tauri::command]
pub async fn clip_fetch_private(app: AppHandle, host_id: String, seq: u32) -> Result<(), String> {
    let path = format!("/api/clipboard?private={seq}");
    let answer = call(&host_id, "GET", &path, Vec::new(), None, Duration::from_secs(20)).await?.ok()?.json()?;
    let text = answer["text"].as_str().ok_or_else(|| fail(0, "the PC sent no text"))?;
    crossing(text.as_bytes());
    set_local_private(&app, text).map_err(|e| fail(0, e))
}

fn read_local_text(_app: &AppHandle) -> Result<String, String> {
    #[cfg(windows)]
    {
        match crate::clipwin::read() {
            Ok(crate::clipwin::Content::Text(text)) => Ok(text),
            // Sent by `clip_paste`, or not at all.
            Ok(crate::clipwin::Content::Private { .. }) => Err(fail(0, "what was copied is marked private; paste it with Ctrl+V")),
            Ok(_) => Ok(String::new()),
            Err(e) => Err(fail(0, e)),
        }
    }
    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        use tauri_plugin_clipboard_manager::ClipboardExt;
        Ok(_app.clipboard().read_text().unwrap_or_default())
    }
    #[cfg(not(any(windows, target_os = "android", target_os = "linux")))]
    Err(fail(0, "no clipboard here"))
}

// ── Files ────────────────────────────────────────────────────────────────────

/// Every window hears these, so each names the window that asked (`window`)
/// and the others ignore it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn progress(app: &AppHandle, window: &str, host_id: &str, direction: &str, name: &str, done: u64, size: u64, index: usize, count: usize) {
    let _ = app.emit(
        "transfer",
        json!({ "hostId": host_id, "window": window, "dir": direction, "name": name, "done": done, "size": size, "index": index, "count": count }),
    );
}

/// Files dropped onto each window lately. The page hands the paths back to
/// `send_files`; only paths the system itself reported as dropped are taken,
/// so the page cannot be made to send a file nobody chose.
static DROPPED: Mutex<Vec<(String, std::path::PathBuf, std::time::Instant)>> = Mutex::new(Vec::new());
const DROP_KEPT: Duration = Duration::from_secs(10 * 60);

/// Called for every drop on a window (see `lib.rs`).
pub fn dropped(window: &str, paths: &[std::path::PathBuf]) {
    let mut dropped = DROPPED.lock().unwrap_or_else(|e| e.into_inner());
    dropped.retain(|(_, _, at)| at.elapsed() < DROP_KEPT);
    dropped.extend(paths.iter().map(|path| (window.to_string(), path.clone(), std::time::Instant::now())));
}

/// Takes `path` off the list if it was dropped on `window` lately.
pub(crate) fn was_dropped(window: &str, path: &std::path::Path) -> bool {
    let mut dropped = DROPPED.lock().unwrap_or_else(|e| e.into_inner());
    dropped.retain(|(_, _, at)| at.elapsed() < DROP_KEPT);
    match dropped.iter().position(|(on, what, _)| on == window && what == path) {
        Some(found) => {
            dropped.swap_remove(found);
            true
        }
        None => false,
    }
}

/// A file to send: its name, size and an open handle.
struct Outgoing {
    name: String,
    size: u64,
    file: std::fs::File,
}

/// Opens a picked or dropped file (a path, or on Android a content:// address).
fn open_outgoing(_app: &AppHandle, path: tauri_plugin_fs::FilePath) -> Result<Option<Outgoing>, String> {
    match path {
        tauri_plugin_fs::FilePath::Path(p) => {
            let meta = std::fs::metadata(&p).map_err(|e| fail(0, format!("{}: {e}", p.display())))?;
            if !meta.is_file() {
                return Ok(None); // a folder
            }
            let file = std::fs::File::open(&p).map_err(|e| fail(0, format!("{}: {e}", p.display())))?;
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
            Ok(Some(Outgoing { name, size: meta.len(), file }))
        }
        #[cfg(target_os = "android")]
        tauri_plugin_fs::FilePath::Url(url) => {
            use tauri_plugin_fs::FsExt;
            let name = crate::keystore::file_name(url.as_str()).unwrap_or_else(|_| "file".into());
            let mut options = tauri_plugin_fs::OpenOptions::new();
            options.read(true);
            let file = _app.fs().open(tauri_plugin_fs::FilePath::Url(url), options).map_err(|e| fail(0, format!("{name}: {e}")))?;
            let size = file.metadata().map(|m| m.len()).map_err(|e| fail(0, format!("{name}: {e}")))?;
            Ok(Some(Outgoing { name, size, file }))
        }
        #[cfg(not(target_os = "android"))]
        tauri_plugin_fs::FilePath::Url(url) => Err(fail(0, format!("can't open {url}"))),
    }
}

/// Sends files to the PC's Downloads folder: the dropped `paths`, or if none,
/// the ones picked in the file picker.
#[tauri::command]
pub async fn send_files(app: AppHandle, window: tauri::WebviewWindow, host_id: String, paths: Option<Vec<String>>) -> Result<Value, String> {
    let window = window.label().to_string();
    let chosen: Vec<tauri_plugin_fs::FilePath> = match paths {
        Some(paths) => {
            let paths: Vec<std::path::PathBuf> = paths.into_iter().map(Into::into).collect();
            if let Some(stray) = paths.iter().find(|path| !was_dropped(&window, path)) {
                return Err(fail(0, format!("{} was not dropped on this window, so it was not sent", stray.display())));
            }
            paths.into_iter().map(tauri_plugin_fs::FilePath::Path).collect()
        }
        None => {
            use tauri_plugin_dialog::DialogExt;
            let dialog = app.dialog().clone();
            let picked = tokio::task::spawn_blocking(move || dialog.file().set_title("Send files to the PC").blocking_pick_files())
                .await
                .map_err(|e| fail(0, e))?;
            match picked {
                Some(list) => list,
                None => return Ok(json!({ "cancelled": true })),
            }
        }
    };
    let mut outgoing = Vec::new();
    let mut folders = 0;
    for path in chosen {
        match open_outgoing(&app, path)? {
            Some(file) => outgoing.push(file),
            None => folders += 1,
        }
    }
    if outgoing.is_empty() {
        return Err(fail(0, if folders > 0 { "folders can't be sent yet; choose the files inside" } else { "no files to send" }));
    }
    let count = outgoing.len();
    let mut ids: Vec<String> = Vec::new();
    let result = async {
        for (index, out) in outgoing.iter_mut().enumerate() {
            let started = call_json(&host_id, "POST", "/api/files/start", json!({ "name": out.name, "size": out.size })).await?;
            let id = started["id"].as_str().unwrap_or_default().to_string();
            ids.push(id.clone());
            let mut sent = 0u64;
            progress(&app, &window, &host_id, "up", &out.name, 0, out.size, index, count);
            while sent < out.size {
                let mut piece = Vec::with_capacity(CHUNK);
                (&mut out.file).take(CHUNK as u64).read_to_end(&mut piece).map_err(|e| fail(0, format!("{}: {e}", out.name)))?;
                if piece.is_empty() {
                    return Err(fail(0, format!("{} got shorter while it was being sent", out.name)));
                }
                let path = format!("/api/files/chunk?id={id}&offset={sent}");
                let length = piece.len() as u64;
                call(&host_id, "POST", &path, piece, Some("application/octet-stream"), Duration::from_secs(120)).await?.ok()?;
                sent += length;
                progress(&app, &window, &host_id, "up", &out.name, sent, out.size, index, count);
            }
        }
        call_json(&host_id, "POST", "/api/files/finish", json!({ "ids": ids })).await
    }
    .await;
    match result {
        Ok(mut saved) => {
            saved["folders"] = json!(folders);
            let _ = app.emit("transfer", json!({ "hostId": host_id, "window": window, "dir": "up", "finished": true, "result": saved }));
            Ok(saved)
        }
        Err(e) => {
            let _ = call_json(&host_id, "POST", "/api/files/cancel", json!({ "ids": ids })).await;
            let _ = app.emit("transfer", json!({ "hostId": host_id, "window": window, "dir": "up", "failed": e }));
            Err(e)
        }
    }
}

#[derive(Deserialize)]
pub struct Offered {
    name: String,
    size: u64,
}

/// A name that is safe to save under: no folders, no characters a file name
/// can't hold, and short enough to save even with the few characters this app
/// adds to it while the file arrives (a name can be 255 long at most).
pub(crate) fn safe_name(given: &str) -> String {
    const LONGEST: usize = 150;
    let base = given.rsplit(['/', '\\']).next().unwrap_or("");
    let name: String = base.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
    let mut name = name.trim().trim_end_matches(['.', ' ']).to_string();
    let length = |text: &str| text.encode_utf16().count();
    if length(&name) > LONGEST {
        // Keep the ending (".pdf"), which says what the file is.
        let ending = match name.rfind('.') {
            Some(dot) if dot > 0 && length(&name[dot..]) <= 16 => name[dot..].to_string(),
            _ => String::new(),
        };
        let mut stem: String = name[..name.len() - ending.len()].to_string();
        while length(&stem) + length(&ending) > LONGEST {
            stem.pop();
        }
        name = format!("{}{ending}", stem.trim_end_matches(['.', ' ']));
    }
    if name.is_empty() { "file".into() } else { name }
}

/// Fetches the files copied on the PC. Windows: into Downloads, then onto the
/// clipboard here so they can be pasted into any folder. Android: each one
/// where the person chooses to save it.
#[tauri::command]
pub async fn get_files(app: AppHandle, window: tauri::WebviewWindow, host_id: String, seq: u64, files: Vec<Offered>) -> Result<Value, String> {
    let window = window.label().to_string();
    let count = files.len();
    let mut saved: Vec<String> = Vec::new();
    #[cfg(desktop)]
    let folder = {
        use tauri::Manager;
        app.path().download_dir().map_err(|e| fail(0, format!("could not find Downloads: {e}")))?
    };
    for (index, offered) in files.iter().enumerate() {
        let name = safe_name(&offered.name);
        #[cfg(desktop)]
        let (mut target, final_path, part) = {
            let final_path = unused_path(&folder, &name);
            // A name of its own while it arrives: two fetches of the same
            // file at once must not write into each other.
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let part = final_path.with_file_name(format!(".{name}.{}-{n}.owndesk-part", std::process::id()));
            let file = std::fs::File::create_new(&part).map_err(|e| fail(0, format!("{}: {e}", part.display())))?;
            (file, final_path, part)
        };
        #[cfg(mobile)]
        let mut target = {
            use tauri_plugin_dialog::DialogExt;
            use tauri_plugin_fs::FsExt;
            let dialog = app.dialog().clone();
            let suggested = name.clone();
            let chosen = tokio::task::spawn_blocking(move || dialog.file().set_file_name(suggested).blocking_save_file())
                .await
                .map_err(|e| fail(0, e))?;
            let Some(chosen) = chosen else { continue }; // skipped this one
            let mut options = tauri_plugin_fs::OpenOptions::new();
            options.read(false).write(true).truncate(true).create(true);
            app.fs().open(chosen, options).map_err(|e| fail(0, format!("{name}: {e}")))?
        };
        let mut got = 0u64;
        progress(&app, &window, &host_id, "down", &name, 0, offered.size, index, count);
        let fetched = async {
            while got < offered.size {
                let path = format!("/api/clipboard/file?seq={seq}&i={index}&offset={got}");
                let piece = call(&host_id, "GET", &path, Vec::new(), None, Duration::from_secs(120)).await?.ok()?.body;
                if piece.is_empty() {
                    return Err(fail(0, format!("{name} got shorter on the PC while it was being copied")));
                }
                if piece.len() as u64 > offered.size - got {
                    return Err(fail(0, format!("the PC sent more of {name} than it said there was")));
                }
                target.write_all(&piece).map_err(|e| fail(0, format!("{name}: {e}")))?;
                got += piece.len() as u64;
                progress(&app, &window, &host_id, "down", &name, got, offered.size, index, count);
            }
            target.flush().map_err(|e| fail(0, format!("{name}: {e}")))
        }
        .await;
        drop(target);
        #[cfg(desktop)]
        {
            if let Err(e) = fetched {
                let _ = std::fs::remove_file(&part);
                let _ = app.emit("transfer", json!({ "hostId": host_id, "window": window, "dir": "down", "failed": e }));
                return Err(e);
            }
            // The name may have been taken while this one arrived; never
            // write over a file that is already there.
            let final_path = if final_path.exists() { unused_path(&folder, &name) } else { final_path };
            std::fs::rename(&part, &final_path).map_err(|e| fail(0, format!("{name}: {e}")))?;
            saved.push(final_path.display().to_string());
        }
        #[cfg(mobile)]
        {
            if let Err(e) = fetched {
                let _ = app.emit("transfer", json!({ "hostId": host_id, "window": window, "dir": "down", "failed": e }));
                return Err(e);
            }
            saved.push(name.clone());
        }
    }
    #[cfg(windows)]
    {
        let paths: Vec<std::path::PathBuf> = saved.iter().map(std::path::PathBuf::from).collect();
        if !paths.is_empty() && crate::clipwin::write_files(&paths).is_ok() {
            local_own();
        }
    }
    #[cfg(desktop)]
    let folder = folder.display().to_string();
    #[cfg(mobile)]
    let folder = String::new();
    let result = json!({ "saved": saved, "folder": folder });
    let _ = app.emit("transfer", json!({ "hostId": host_id, "window": window, "dir": "down", "finished": true, "result": result }));
    Ok(result)
}

/// `folder\name`, or `folder\name (2).ext` and so on if that is taken.
#[cfg(desktop)]
pub(crate) fn unused_path(folder: &std::path::Path, name: &str) -> std::path::PathBuf {
    let first = folder.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(at) if at > 0 => (&name[..at], &name[at..]),
        _ => (name, ""),
    };
    (2..).map(|n| folder.join(format!("{stem} ({n}){ext}"))).find(|p| !p.exists()).unwrap()
}

/// Opens Explorer with a saved file selected.
#[cfg(windows)]
#[tauri::command]
pub fn show_in_folder(path: String) -> Result<(), String> {
    let path = std::path::PathBuf::from(path);
    if !path.exists() {
        return Err(fail(0, "that file is no longer there"));
    }
    std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn().map_err(|e| fail(0, e))?;
    Ok(())
}

/// Opens the file manager at the folder a saved file is in. (Selecting the
/// file itself has no one way that every Linux desktop understands.)
#[cfg(all(desktop, not(windows)))]
#[tauri::command]
pub fn show_in_folder(path: String) -> Result<(), String> {
    let path = std::path::PathBuf::from(path);
    if !path.exists() {
        return Err(fail(0, "that file is no longer there"));
    }
    let folder = if path.is_dir() { path.as_path() } else { path.parent().unwrap_or(std::path::Path::new("/")) };
    std::process::Command::new("xdg-open").arg(folder).spawn().map_err(|e| fail(0, e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_names_are_shortened_but_keep_their_ending() {
        let long = format!("{}.pdf", "a".repeat(400));
        let name = safe_name(&long);
        assert_eq!(name.encode_utf16().count(), 150);
        assert!(name.ends_with(".pdf"));
        // Characters that take two UTF-16 units each are counted as such, and never cut in half.
        let name = safe_name(&format!("{}.txt", "\u{1F600}".repeat(200)));
        assert!(name.encode_utf16().count() <= 150 && name.ends_with(".txt"));
        // An ending too long to be one is not kept at the cost of everything else.
        assert_eq!(safe_name(&format!("x.{}", "b".repeat(300))).encode_utf16().count(), 150);
        assert_eq!(safe_name("short.txt"), "short.txt");
    }

    #[test]
    fn only_files_dropped_on_this_window_may_be_sent() {
        let (here, there) = (std::path::PathBuf::from(r"C:\dropped\here.txt"), std::path::PathBuf::from(r"C:\dropped\there.txt"));
        dropped("test-window-a", std::slice::from_ref(&here));
        dropped("test-window-b", std::slice::from_ref(&there));
        assert!(!was_dropped("test-window-a", &there), "dropped on another window");
        assert!(!was_dropped("test-window-a", std::path::Path::new(r"C:\Users\someone\secret.txt")), "never dropped");
        assert!(was_dropped("test-window-a", &here));
        assert!(!was_dropped("test-window-a", &here), "one drop sends once");
        assert!(was_dropped("test-window-b", &there));
    }

    #[test]
    fn names_are_made_safe() {
        assert_eq!(safe_name("..\\..\\evil.exe"), "evil.exe");
        assert_eq!(safe_name("a/b:c?.txt"), "b_c_.txt");
        assert_eq!(safe_name(" . "), "file");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod clipboard_tests {
    use super::*;

    /// Text offered by the Linux host side, private or not, as the app sees
    /// it: the mark one of them sets is the mark the other looks for.
    #[test]
    #[ignore = "needs an X11 screen, and replaces what is on its clipboard"]
    fn the_mark_is_seen() {
        for private in [true, false, true] {
            crate::phonehost::linuxside::offer_text("hunter2".into(), private);
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(x11_mark().unwrap(), private);
        }
    }
}
