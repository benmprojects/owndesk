//! Clipboard sync and file transfer, done in the signed-in user's session
//! (under the service, by the window helper, so files are saved as that user).
//! The caller has already checked the device's permissions and that it has a
//! session open.
//!
//! The API, all under the pinned HTTPS connection:
//!   GET  /api/clipboard                 → {seq}: where the clipboard is now
//!   GET  /api/clipboard?since=N         → waits up to 25 s for a change, then
//!        {seq, kind: text|image|files|private|own|empty, text?, size?,
//!        files?, folders?, fetch?}
//!   GET  /api/clipboard?private=N       → {text}: text the PC marked private
//!        (a password manager's copy), because the person asked for it
//!   GET  /api/clipboard/image?seq=N     → the picture, as PNG
//!   GET  /api/clipboard/file?seq=N&i=I&offset=O → up to 4 MB of a copied file
//!   POST /api/clipboard {text, private?} → puts text on the clipboard
//!        (private: kept out of the PC's clipboard history, and off the
//!        clipboard after a minute)
//!   POST /api/clipboard/image (PNG)     → puts a picture on the clipboard
//!   POST /api/files/start {name, size}  → {id}: begins receiving a file
//!   POST /api/files/chunk?id=X&offset=O (bytes) → the next part
//!   POST /api/files/finish {ids}        → saves them in Downloads and puts
//!        them on the clipboard: {saved: [{name, size}], folder}
//!   POST /api/files/cancel {ids}
//!
//! Nothing moves while the PC is at the lock or sign-in screen, so a password
//! can't be pasted there.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::clipwin::{self, Content};

/// The largest piece of a file sent or received at once.
pub const CHUNK: usize = 4 << 20;
/// The largest file received.
const MAX_FILE: u64 = 16 << 30;
/// How long a poll waits for the clipboard to change.
const POLL: Duration = Duration::from_secs(25);

/// The clipboard sequence number after this host last set it, so the change
/// isn't sent back to the device that made it.
static OWN: AtomicU32 = AtomicU32::new(0);
/// The picture or files on the clipboard at a sequence number, kept until the
/// clipboard changes so the device can fetch them.
static PICTURE: Mutex<Option<(u32, Vec<u8>)>> = Mutex::new(None);
static FILES: Mutex<Option<(u32, Vec<PathBuf>)>> = Mutex::new(None);

struct Upload {
    file: std::fs::File,
    part: PathBuf,
    name: String,
    size: u64,
    received: u64,
    touched: Instant,
}

static UPLOADS: Mutex<Option<HashMap<String, Upload>>> = Mutex::new(None);

/// A reply: status, content type and body.
pub type Reply = (u16, &'static str, Vec<u8>);

fn json_reply(status: u16, value: Value) -> Reply {
    (status, "application/json", value.to_string().into_bytes())
}

fn text_reply(status: u16, message: impl std::fmt::Display) -> Reply {
    (status, "text/plain; charset=utf-8", message.to_string().into_bytes())
}

fn query(pq: &str) -> HashMap<String, String> {
    pq.split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Whether Windows has this session locked. The desktop on screen does not
/// tell: the lock screen's picture is on the ordinary one, and only the box
/// for the PIN or password has one to itself.
fn session_locked() -> bool {
    use windows::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
    };
    let mut buffer = windows::core::PWSTR::null();
    let mut bytes = 0u32;
    unsafe {
        // Not being told counts as locked.
        if WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, WTSSessionInfoEx, &mut buffer, &mut bytes).is_err() {
            return true;
        }
        let info = buffer.0.cast::<WTSINFOEXW>();
        let locked = (bytes as usize) < size_of::<WTSINFOEXW>()
            || (*info).Level != 1
            || (*info).Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32;
        WTSFreeMemory(buffer.0.cast());
        locked
    }
}

/// Whether the PC is on the normal desktop (not the lock or sign-in screen,
/// nor a UAC prompt).
pub fn on_normal_desktop() -> bool {
    if session_locked() {
        return false;
    }
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::StationsAndDesktops::{CloseDesktop, DESKTOP_ACCESS_FLAGS, OpenInputDesktop};
    unsafe {
        // An ordinary user can't open the secure desktop at all.
        let Ok(desktop) = OpenInputDesktop(Default::default(), false, DESKTOP_ACCESS_FLAGS(0x0001)) else {
            return false;
        };
        let name = crate::input::desktop_name(HANDLE(desktop.0));
        let _ = CloseDesktop(desktop);
        name.eq_ignore_ascii_case("Default")
    }
}

/// Handles one request (method, path with query, body).
pub async fn handle(method: &str, pq: &str, body: Vec<u8>) -> Reply {
    let path = pq.split('?').next().unwrap_or(pq).to_string();
    let q = query(pq);
    let outcome = match (method, path.as_str()) {
        ("GET", "/api/clipboard") if q.contains_key("private") => blocking(move || private_text(&q)).await,
        ("GET", "/api/clipboard") => return poll(q.get("since").and_then(|s| s.parse().ok())).await,
        ("GET", "/api/clipboard/image") => blocking(move || picture(&q)).await,
        ("GET", "/api/clipboard/file") => blocking(move || file_chunk(&q)).await,
        ("POST", "/api/clipboard") => blocking(move || set_text(&body)).await,
        ("POST", "/api/clipboard/image") => blocking(move || set_picture(&body)).await,
        ("POST", "/api/files/start") => blocking(move || start(&body)).await,
        ("POST", "/api/files/chunk") => blocking(move || chunk(&q, &body)).await,
        ("POST", "/api/files/finish") => blocking(move || finish(&body)).await,
        ("POST", "/api/files/cancel") => blocking(move || cancel(&body)).await,
        _ => return text_reply(404, "not found"),
    };
    outcome.unwrap_or_else(|e| text_reply(409, format!("{e:#}")))
}

async fn blocking(work: impl FnOnce() -> Result<Reply> + Send + 'static) -> Result<Reply> {
    tokio::task::spawn_blocking(work).await.context("the transfer stopped unexpectedly")?
}

// ── Clipboard ────────────────────────────────────────────────────────────────

async fn poll(since: Option<u32>) -> Reply {
    let Some(since) = since else {
        return json_reply(200, json!({ "seq": clipwin::sequence() }));
    };
    let until = Instant::now() + POLL;
    loop {
        if clipwin::sequence() != since && on_normal_desktop() {
            // Let the program copying finish before reading.
            return match tokio::task::spawn_blocking(|| {
                let seq = clipwin::settled();
                (seq, describe(seq))
            })
            .await
            {
                Ok((_, Ok(value))) => json_reply(200, value),
                Ok((seq, Err(e))) => json_reply(200, json!({ "seq": seq, "kind": "empty", "why": format!("{e:#}") })),
                Err(e) => text_reply(500, e),
            };
        }
        if Instant::now() >= until {
            return json_reply(200, json!({ "seq": since }));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// What the clipboard holds now, for the device.
fn describe(seq: u32) -> Result<Value> {
    if seq == OWN.load(Ordering::SeqCst) {
        return Ok(json!({ "seq": seq, "kind": "own" }));
    }
    Ok(match clipwin::read()? {
        Content::Text(text) if text.chars().count() <= clipwin::MAX_TEXT => json!({ "seq": seq, "kind": "text", "text": text }),
        Content::Text(_) => json!({ "seq": seq, "kind": "empty", "why": "the copied text is too long to send" }),
        Content::Image(png) => {
            let size = png.len();
            *PICTURE.lock().unwrap_or_else(|e| e.into_inner()) = Some((seq, png));
            json!({ "seq": seq, "kind": "image", "size": size })
        }
        Content::Files(paths) => {
            let mut files = Vec::new();
            let mut list = Vec::new();
            let mut folders = 0;
            for path in paths {
                match std::fs::metadata(&path) {
                    Ok(meta) if meta.is_file() => {
                        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        files.push(json!({ "name": name, "size": meta.len() }));
                        list.push(path);
                    }
                    Ok(_) => folders += 1,
                    Err(_) => {}
                }
            }
            *FILES.lock().unwrap_or_else(|e| e.into_inner()) = Some((seq, list));
            json!({ "seq": seq, "kind": "files", "files": files, "folders": folders })
        }
        // Said, not sent: it stays here unless the person asks for it.
        Content::Private { text } => json!({ "seq": seq, "kind": "private", "fetch": text }),
        Content::Empty => json!({ "seq": seq, "kind": "empty" }),
    })
}

/// Text marked private, for a person who asked for it.
fn private_text(q: &HashMap<String, String>) -> Result<Reply> {
    must_be_on_desktop()?;
    let seq: u32 = q.get("private").and_then(|s| s.parse().ok()).context("which copy? (private)")?;
    let text = clipwin::read_private(seq)?.context("that is no longer on the PC's clipboard")?;
    if text.chars().count() > clipwin::MAX_TEXT {
        bail!("the text is too long");
    }
    Ok(json_reply(200, json!({ "text": text })))
}

fn wanted_seq(q: &HashMap<String, String>) -> Result<u32> {
    q.get("seq").and_then(|s| s.parse().ok()).context("which copy? (seq)")
}

fn picture(q: &HashMap<String, String>) -> Result<Reply> {
    let seq = wanted_seq(q)?;
    match PICTURE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some((at, png)) if *at == seq => Ok((200, "image/png", png.clone())),
        _ => bail!("that picture is no longer on the PC's clipboard"),
    }
}

/// The name and path of copied file `i`, if the clipboard still holds that copy.
pub fn copied_file(seq: u32, i: usize) -> Option<PathBuf> {
    match FILES.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some((at, list)) if *at == seq => list.get(i).cloned(),
        _ => None,
    }
}

fn file_chunk(q: &HashMap<String, String>) -> Result<Reply> {
    let seq = wanted_seq(q)?;
    let i: usize = q.get("i").and_then(|s| s.parse().ok()).context("which file? (i)")?;
    let offset: u64 = q.get("offset").and_then(|s| s.parse().ok()).unwrap_or(0);
    let path = copied_file(seq, i).context("those files are no longer on the PC's clipboard")?;
    let mut file = std::fs::File::open(&path).with_context(|| format!("could not open {}", path.display()))?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::with_capacity(CHUNK);
    file.take(CHUNK as u64).read_to_end(&mut bytes)?;
    Ok((200, "application/octet-stream", bytes))
}

fn must_be_on_desktop() -> Result<()> {
    if !on_normal_desktop() {
        bail!("the PC is at the lock or sign-in screen; nothing can be pasted there");
    }
    Ok(())
}

fn remember_own() {
    OWN.store(clipwin::sequence(), Ordering::SeqCst);
}

fn set_text(body: &[u8]) -> Result<Reply> {
    must_be_on_desktop()?;
    let value: Value = serde_json::from_slice(body).context("expected {text}")?;
    let text = value["text"].as_str().context("expected {text}")?;
    if text.chars().count() > clipwin::MAX_TEXT {
        bail!("the text is too long");
    }
    if value["private"] == true {
        clipwin::write_private(text)?;
    } else {
        clipwin::write_text(text)?;
    }
    remember_own();
    Ok(json_reply(200, json!({ "seq": clipwin::sequence() })))
}

fn set_picture(body: &[u8]) -> Result<Reply> {
    must_be_on_desktop()?;
    clipwin::write_image(body)?;
    remember_own();
    Ok(json_reply(200, json!({ "seq": clipwin::sequence() })))
}

// ── Files sent to the PC ─────────────────────────────────────────────────────

/// The signed-in user's Downloads folder.
pub fn downloads() -> Result<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath};
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Downloads, KNOWN_FOLDER_FLAG(0), None).context("could not find the Downloads folder")?;
        let folder = PathBuf::from(path.to_string()?);
        CoTaskMemFree(Some(path.0 as *const _));
        Ok(folder)
    }
}

/// A file name that is safe to create: no folders, no characters Windows
/// refuses, not a device name.
pub fn safe_name(given: &str) -> String {
    let base = given.rsplit(['/', '\\']).next().unwrap_or("");
    let mut name: String = base
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    name = name.trim().trim_end_matches(['.', ' ']).to_string();
    if name.chars().count() > 180 {
        let (stem, ext) = split_ext(&name);
        let keep: String = stem.chars().take(180 - ext.chars().count().min(20)).collect();
        name = format!("{keep}{}", ext.chars().take(20).collect::<String>());
    }
    let stem = split_ext(&name).0.to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit());
    if name.is_empty() || name.starts_with('.') && name.len() == 1 {
        name = "file".into();
    }
    if reserved {
        name = format!("_{name}");
    }
    name
}

/// "name" and ".ext" (the extension is empty if there is none).
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 => (&name[..at], &name[at..]),
        _ => (name, ""),
    }
}

/// `folder\name`, or `folder\name (2).ext` and so on if that is taken.
pub fn unused_path(folder: &Path, name: &str) -> PathBuf {
    let first = folder.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = split_ext(name);
    (2..).map(|n| folder.join(format!("{stem} ({n}){ext}"))).find(|p| !p.exists()).unwrap()
}

/// Drops uploads nobody has touched for ten minutes.
fn sweep(uploads: &mut HashMap<String, Upload>) {
    uploads.retain(|_, u| {
        let keep = u.touched.elapsed() < Duration::from_secs(600);
        if !keep {
            let _ = std::fs::remove_file(&u.part);
        }
        keep
    });
}

fn start(body: &[u8]) -> Result<Reply> {
    let value: Value = serde_json::from_slice(body).context("expected {name, size}")?;
    let name = safe_name(value["name"].as_str().unwrap_or(""));
    let size = value["size"].as_u64().context("expected {name, size}")?;
    if size > MAX_FILE {
        bail!("{name} is too big (the most is 16 GB)");
    }
    let folder = downloads()?;
    let id: String = crate::store::random_bytes::<8>().iter().map(|b| format!("{b:02x}")).collect();
    let part = folder.join(format!(".owndesk-{id}.part"));
    let file = std::fs::File::create(&part).with_context(|| format!("could not write in {}", folder.display()))?;
    file.set_len(0)?;
    let mut guard = UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
    let uploads = guard.get_or_insert_with(HashMap::new);
    sweep(uploads);
    if uploads.len() >= 64 {
        let _ = std::fs::remove_file(&part);
        bail!("too many files at once");
    }
    uploads.insert(id.clone(), Upload { file, part, name, size, received: 0, touched: Instant::now() });
    Ok(json_reply(200, json!({ "id": id })))
}

fn chunk(q: &HashMap<String, String>, body: &[u8]) -> Result<Reply> {
    let id = q.get("id").context("which file? (id)")?;
    let offset: u64 = q.get("offset").and_then(|s| s.parse().ok()).context("where? (offset)")?;
    let mut guard = UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
    let upload = guard.as_mut().and_then(|u| u.get_mut(id)).context("that file transfer has ended")?;
    if offset != upload.received {
        bail!("expected the part at {}, not {offset}", upload.received);
    }
    if upload.received + body.len() as u64 > upload.size {
        bail!("more was sent than the file's size");
    }
    upload.file.write_all(body).context("could not write the file (is the disk full?)")?;
    upload.received += body.len() as u64;
    upload.touched = Instant::now();
    Ok(json_reply(200, json!({ "received": upload.received })))
}

fn ids(body: &[u8]) -> Result<Vec<String>> {
    let value: Value = serde_json::from_slice(body).context("expected {ids}")?;
    Ok(value["ids"].as_array().context("expected {ids}")?.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
}

fn finish(body: &[u8]) -> Result<Reply> {
    let wanted = ids(body)?;
    let folder = downloads()?;
    let mut done = Vec::new();
    {
        let mut guard = UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
        let uploads = guard.get_or_insert_with(HashMap::new);
        for id in &wanted {
            let complete = uploads.get(id).map(|u| u.received == u.size).context("that file transfer has ended")?;
            if !complete {
                bail!("a file was not sent completely");
            }
        }
        for id in &wanted {
            let upload = uploads.remove(id).unwrap();
            upload.file.sync_all().ok();
            drop(upload.file);
            let path = unused_path(&folder, &upload.name);
            std::fs::rename(&upload.part, &path).with_context(|| format!("could not save {}", upload.name))?;
            done.push((path, upload.size));
        }
    }
    let saved: Vec<Value> = done
        .iter()
        .map(|(p, size)| json!({ "name": p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "size": size }))
        .collect();
    // Also put them on the clipboard, so they can be pasted into any folder.
    let mut on_clipboard = false;
    if on_normal_desktop() {
        let paths: Vec<PathBuf> = done.into_iter().map(|(p, _)| p).collect();
        on_clipboard = clipwin::write_files(&paths).is_ok();
        if on_clipboard {
            remember_own();
        }
    }
    Ok(json_reply(200, json!({ "saved": saved, "folder": folder.display().to_string(), "clipboard": on_clipboard })))
}

fn cancel(body: &[u8]) -> Result<Reply> {
    let wanted = ids(body)?;
    let mut guard = UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(uploads) = guard.as_mut() {
        for id in wanted {
            if let Some(upload) = uploads.remove(&id) {
                drop(upload.file);
                let _ = std::fs::remove_file(&upload.part);
            }
        }
    }
    Ok(json_reply(200, json!({ "cancelled": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_made_safe() {
        assert_eq!(safe_name("..\\..\\Windows\\evil.exe"), "evil.exe");
        assert_eq!(safe_name("a/b/c.txt"), "c.txt");
        assert_eq!(safe_name("CON.txt"), "_CON.txt");
        assert_eq!(safe_name("com1"), "_com1");
        assert_eq!(safe_name("report: final?.docx"), "report_ final_.docx");
        assert_eq!(safe_name("trailing. . "), "trailing");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name("..."), "file");
        assert!(safe_name(&"x".repeat(400)).chars().count() <= 180);
    }

    #[test]
    fn taken_names_get_a_number() {
        let folder = std::env::temp_dir().join(format!("owndesk-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), b"1").unwrap();
        std::fs::write(folder.join("a (2).txt"), b"2").unwrap();
        assert_eq!(unused_path(&folder, "a.txt"), folder.join("a (3).txt"));
        assert_eq!(unused_path(&folder, "b"), folder.join("b"));
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
