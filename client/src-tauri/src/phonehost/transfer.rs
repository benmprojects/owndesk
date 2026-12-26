//! Clipboard and files from a viewer to the phone, with the PC host's API
//! (src/transfer.rs) so the apps work unchanged:
//!   GET  /api/clipboard[?since=N]   → the phone never reports a change:
//!        Android doesn't let a background app read the clipboard
//!   POST /api/clipboard {text, private?} → puts text on the phone's clipboard
//!   POST /api/files/start {name, size} → {id}
//!   POST /api/files/chunk?id=X&offset=O (bytes)
//!   POST /api/files/finish {ids}    → saved in the phone's Downloads
//!   POST /api/files/cancel {ids}
//! The device must have a session open, control, and the clipboard or files
//! permission.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Query, RawQuery};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use super::audit::{self, Event};
use super::{auth, bridge, store};

const CHUNK: usize = 4 << 20;
const MAX_FILE: u64 = 16 << 30;

struct Upload {
    file: std::fs::File,
    part: PathBuf,
    name: String,
    size: u64,
    received: u64,
    touched: Instant,
}

static UPLOADS: Mutex<Option<HashMap<String, Upload>>> = Mutex::new(None);
static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

fn uploads() -> std::sync::MutexGuard<'static, Option<HashMap<String, Upload>>> {
    UPLOADS.lock().unwrap_or_else(|e| e.into_inner())
}

fn folder() -> PathBuf {
    let dir = store::data_dir().join("uploads");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn refuse(status: StatusCode, why: &str) -> Response {
    (status, why.to_string()).into_response()
}

/// The checks every transfer call makes.
async fn allowed(device: &store::Device, files: bool) -> Result<(), Response> {
    if !super::session_open(&device.id).await {
        return Err(refuse(StatusCode::CONFLICT, super::named!("Open this ", "'s screen first.")));
    }
    if !device.perms.control {
        return Err(refuse(StatusCode::FORBIDDEN, super::named!("This device may only watch this ", ".")));
    }
    let (ok, what) = if files { (device.perms.files, "send files to") } else { (device.perms.clipboard, "use the clipboard of") };
    if !ok {
        return Err(refuse(StatusCode::FORBIDDEN, &format!("This device may not {what} this {}.", super::WHAT)));
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct Since {
    since: Option<u32>,
}

/// The phone's clipboard can't be read in the background, so it never
/// changes as far as a viewer can tell. Waits like the PC does, so a viewer's
/// watcher polls slowly.
pub async fn poll(auth::Authed(device): auth::Authed, Query(q): Query<Since>) -> Response {
    if let Err(r) = allowed(&device, false).await {
        return r;
    }
    let seq = SEQ.load(std::sync::atomic::Ordering::SeqCst);
    if q.since.is_some() {
        tokio::time::sleep(Duration::from_secs(25)).await;
    }
    axum::Json(json!({ "seq": seq })).into_response()
}

#[derive(Deserialize)]
pub struct Text {
    text: String,
    /// A password or the like: the clipboard is told so.
    #[serde(default)]
    private: bool,
}

pub async fn set_text(auth::Authed(device): auth::Authed, axum::Json(body): axum::Json<Text>) -> Response {
    if let Err(r) = allowed(&device, false).await {
        return r;
    }
    if body.text.chars().count() > 1_000_000 {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, super::named!("That text is too long for the ", "'s clipboard."));
    }
    bridge::send(&json!({ "op": "clip", "text": body.text, "private": body.private }));
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    axum::Json(json!({ "seq": seq })).into_response()
}

pub async fn set_picture(_device: auth::Authed) -> Response {
    refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, super::named!("Pictures can't be put on the ", "'s clipboard. Send the picture as a file instead."))
}

/// A file name that is safe to save (as the PC host's `safe_name`).
fn safe_name(given: &str) -> String {
    let name: String = given
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c })
        .collect();
    let name = name.trim().trim_matches('.').trim().to_string();
    if name.is_empty() { "file".into() } else { name.chars().take(120).collect() }
}

#[derive(Deserialize)]
pub struct Start {
    name: String,
    size: u64,
}

pub async fn start(auth::Authed(device): auth::Authed, axum::Json(body): axum::Json<Start>) -> Response {
    if let Err(r) = allowed(&device, true).await {
        return r;
    }
    if body.size > MAX_FILE {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "That file is too big to send (16 GB at most).");
    }
    let id = store::b64(&store::random_bytes::<12>());
    let part = folder().join(format!("{id}.part"));
    let file = match std::fs::File::create(&part) {
        Ok(file) => file,
        Err(e) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, &format!("Could not start the file on the {}: {e}", super::WHAT)),
    };
    let mut uploads = uploads();
    let map = uploads.get_or_insert_with(HashMap::new);
    // Forget uploads nobody finished.
    map.retain(|_, u| {
        let stale = u.touched.elapsed() > Duration::from_secs(600);
        if stale {
            let _ = std::fs::remove_file(&u.part);
        }
        !stale
    });
    map.insert(id.clone(), Upload { file, part, name: safe_name(&body.name), size: body.size, received: 0, touched: Instant::now() });
    axum::Json(json!({ "id": id })).into_response()
}

pub async fn chunk(auth::Authed(device): auth::Authed, RawQuery(q): RawQuery, body: Bytes) -> Response {
    if let Err(r) = allowed(&device, true).await {
        return r;
    }
    let q: HashMap<String, String> = q
        .unwrap_or_default()
        .split('&')
        .filter_map(|p| p.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect();
    let (Some(id), Some(offset)) = (q.get("id"), q.get("offset").and_then(|o| o.parse::<u64>().ok())) else {
        return refuse(StatusCode::BAD_REQUEST, "id and offset are needed");
    };
    if body.len() > CHUNK {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "too large a piece");
    }
    let mut uploads = uploads();
    let Some(upload) = uploads.as_mut().and_then(|m| m.get_mut(id)) else {
        return refuse(StatusCode::NOT_FOUND, "That file transfer was cancelled or timed out. Send it again.");
    };
    if offset != upload.received || upload.received + body.len() as u64 > upload.size {
        return refuse(StatusCode::CONFLICT, "pieces arrived out of order");
    }
    if let Err(e) = upload.file.write_all(&body) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, &format!("Could not write the file on the {}: {e}", super::WHAT));
    }
    upload.received += body.len() as u64;
    upload.touched = Instant::now();
    axum::Json(json!({ "received": upload.received })).into_response()
}

#[derive(Deserialize)]
pub struct Ids {
    ids: Vec<String>,
}

pub async fn finish(auth::Authed(device): auth::Authed, axum::Json(body): axum::Json<Ids>) -> Response {
    if let Err(r) = allowed(&device, true).await {
        return r;
    }
    let mut ready = Vec::new();
    {
        let mut uploads = uploads();
        for id in &body.ids {
            let Some(upload) = uploads.as_mut().and_then(|m| m.remove(id)) else { continue };
            let _ = upload.file.sync_all();
            if upload.received != upload.size {
                let _ = std::fs::remove_file(&upload.part);
                continue;
            }
            ready.push((id.clone(), upload.part, upload.name, upload.size));
        }
    }
    let mut saved = Vec::new();
    for (id, part, name, size) in ready {
        // The Android side moves it into Downloads and says so.
        let mut events = bridge::events();
        bridge::send(&json!({ "op": "save", "id": id, "path": part.display().to_string(), "name": name }));
        let answer = tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                match events.recv().await {
                    Ok(event) if event["t"] == "saved" && event["id"] == id.as_str() => return Some(event),
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => return None,
                }
            }
        })
        .await
        .ok()
        .flatten();
        match answer {
            Some(event) if event["ok"] == true => {
                let name = event["name"].as_str().unwrap_or(&name).to_string();
                audit::record(Event::FileReceived, &format!("\"{name}\" ({size} bytes) from \"{}\" ({})", device.name, device.id));
                saved.push(json!({ "name": name, "size": size }));
            }
            other => {
                let _ = std::fs::remove_file(&part);
                let why = other.as_ref().and_then(|e| e["why"].as_str()).unwrap_or(super::named!("the ", " didn't answer")).to_string();
                return refuse(StatusCode::INTERNAL_SERVER_ERROR, &format!("Could not save {name} on the {}: {why}", super::WHAT));
            }
        }
    }
    axum::Json(json!({ "saved": saved, "folder": super::named!("Downloads (on the ", ")"), "clipboard": false })).into_response()
}

pub async fn cancel(auth::Authed(device): auth::Authed, axum::Json(body): axum::Json<Ids>) -> Response {
    if let Err(r) = allowed(&device, true).await {
        return r;
    }
    let mut uploads = uploads();
    for id in &body.ids {
        if let Some(upload) = uploads.as_mut().and_then(|m| m.remove(id)) {
            let _ = std::fs::remove_file(&upload.part);
        }
    }
    axum::Json(json!({ "cancelled": true })).into_response()
}

/// Files copied on the phone can't be offered (see the top of this file).
pub async fn nothing(_device: auth::Authed) -> Response {
    refuse(StatusCode::NOT_FOUND, super::named!("Nothing was copied on the ", "."))
}

#[cfg(test)]
mod tests {
    use super::safe_name;

    #[test]
    fn names_are_made_safe() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("a<b>.txt"), "a_b_.txt");
        assert_eq!(safe_name("   "), "file");
    }
}
