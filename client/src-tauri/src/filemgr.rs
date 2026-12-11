//! The file manager: looking through a PC's folders, and copying files and
//! folders both ways. The PC allows it only for a device with the "browse
//! files" permission, and only while this device has a session open.
//!
//! The page shows the PC's side. This device's side stays with the system's
//! own dialogs: files and folders to send are picked there (or dropped on the
//! window), and what is fetched goes into a folder chosen there. The page
//! never gets to look through this device's files itself.
//!
//! A copy that is interrupted carries on where it stopped the next time the
//! same file is copied to the same place: while it arrives, a file sits
//! beside where it is going under a name of its own (`.name.tag.owndesk-part`).

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter};

use crate::fail;
use crate::transfer::{CHUNK, call, call_json, progress, safe_name};

/// The most files in one copy, so a slip (a whole drive) can't run for days.
const MOST_FILES: usize = 20_000;

/// Windows whose copy was asked to stop.
static STOPPED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn stopped(window: &str) -> bool {
    STOPPED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|set| set.contains(window))
}

fn set_stopped(window: &str, stop: bool) {
    let mut set = STOPPED.lock().unwrap_or_else(|e| e.into_inner());
    let set = set.get_or_insert_with(HashSet::new);
    if stop {
        set.insert(window.to_string());
    } else {
        set.remove(window);
    }
}

/// Stops the copy this window started, at the next part.
#[tauri::command]
pub fn fs_cancel(window: tauri::WebviewWindow) {
    set_stopped(window.label(), true);
}

/// %XX for everything but letters, digits and a few safe marks: the path of
/// a request can't hold spaces or anything that could end it early.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `folder\name` on the PC.
fn remote_join(folder: &str, name: &str) -> String {
    format!("{}\\{name}", folder.trim_end_matches('\\'))
}

/// The tag in a part file's name: which file (by size and date) it is part of.
fn tag(size: u64, modified: u64) -> String {
    let mut tag: u32 = 0x811C_9DC5;
    for byte in format!("{size}:{modified}").bytes() {
        tag = (tag ^ byte as u32).wrapping_mul(0x0100_0193);
    }
    format!("{tag:08x}")
}

// ── looking, and small changes ──────────────────────────────────────────────

/// A folder on the PC, or with no path the places to start from.
#[tauri::command]
pub async fn fs_list(host_id: String, path: String) -> Result<Value, String> {
    let path = format!("/api/fs/list?path={}", escape(&path));
    call(&host_id, "GET", &path, Vec::new(), None, Duration::from_secs(60)).await?.ok()?.json()
}

#[tauri::command]
pub async fn fs_mkdir(host_id: String, path: String) -> Result<Value, String> {
    call_json(&host_id, "POST", "/api/fs/mkdir", json!({ "path": path })).await
}

#[tauri::command]
pub async fn fs_rename(host_id: String, path: String, name: String) -> Result<Value, String> {
    call_json(&host_id, "POST", "/api/fs/rename", json!({ "path": path, "name": name })).await
}

/// To the PC's Recycle Bin.
#[tauri::command]
pub async fn fs_delete(host_id: String, paths: Vec<String>) -> Result<Value, String> {
    call_json(&host_id, "POST", "/api/fs/delete", json!({ "paths": paths })).await
}

// ── sending to the PC ───────────────────────────────────────────────────────

/// One file to send: where it goes on the PC, and where it is here.
struct Outgoing {
    to: String,
    name: String,
    size: u64,
    modified: u64,
    file: std::fs::File,
}

fn modified_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0)
}

/// Adds `path` (a file, or a folder and all inside it) to what is to be sent
/// into `to` on the PC. Folders to make there are listed in `folders`.
fn gather(path: &std::path::Path, to: &str, files: &mut Vec<Outgoing>, folders: &mut Vec<String>) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|e| fail(0, format!("{}: {e}", path.display())))?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if name.is_empty() {
        return Err(fail(0, "a whole drive can't be sent; choose the folders inside"));
    }
    let target = remote_join(to, &name);
    if meta.is_dir() {
        folders.push(target.clone());
        let inside = std::fs::read_dir(path).map_err(|e| fail(0, format!("{}: {e}", path.display())))?;
        for entry in inside.flatten() {
            // Links to other places are left out: a folder that points back
            // at one above it would never end.
            if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                continue;
            }
            gather(&entry.path(), &target, files, folders)?;
        }
    } else if meta.is_file() {
        if files.len() >= MOST_FILES {
            return Err(fail(0, format!("that is more than {MOST_FILES} files; send it in smaller pieces")));
        }
        let file = std::fs::File::open(path).map_err(|e| fail(0, format!("{}: {e}", path.display())))?;
        files.push(Outgoing { to: target, name, size: meta.len(), modified: modified_secs(&meta), file });
    }
    Ok(())
}

/// Sends files and folders into `dest` on the PC: the dropped `paths`, or if
/// none, what is picked in the system's dialog (`folder`: pick a folder).
#[tauri::command]
pub async fn fs_upload(
    app: AppHandle,
    window: tauri::WebviewWindow,
    host_id: String,
    dest: String,
    paths: Option<Vec<String>>,
    folder: bool,
) -> Result<Value, String> {
    let window = window.label().to_string();
    let mut files: Vec<Outgoing> = Vec::new();
    let mut folders: Vec<String> = Vec::new();
    match paths {
        // Only what the system itself reported as dropped on this window.
        Some(paths) => {
            let paths: Vec<std::path::PathBuf> = paths.into_iter().map(Into::into).collect();
            if let Some(stray) = paths.iter().find(|path| !crate::transfer::was_dropped(&window, path)) {
                return Err(fail(0, format!("{} was not dropped on this window, so it was not sent", stray.display())));
            }
            for path in paths {
                gather(&path, &dest, &mut files, &mut folders)?;
            }
        }
        None => {
            use tauri_plugin_dialog::DialogExt;
            let dialog = app.dialog().clone();
            #[cfg(desktop)]
            let picked = tokio::task::spawn_blocking(move || {
                if folder {
                    dialog.file().set_title("Send a folder to the PC").blocking_pick_folders()
                } else {
                    dialog.file().set_title("Send files to the PC").blocking_pick_files()
                }
            })
            .await
            .map_err(|e| fail(0, e))?;
            #[cfg(mobile)]
            let picked = {
                if folder {
                    return Err(fail(0, "folders can be sent from the Windows app; on a phone, choose the files"));
                }
                tokio::task::spawn_blocking(move || dialog.file().blocking_pick_files()).await.map_err(|e| fail(0, e))?
            };
            let Some(picked) = picked else { return Ok(json!({ "cancelled": true })) };
            for one in picked {
                match one {
                    tauri_plugin_fs::FilePath::Path(path) => gather(&path, &dest, &mut files, &mut folders)?,
                    // A phone's picker gives an address, not a path.
                    #[cfg(target_os = "android")]
                    tauri_plugin_fs::FilePath::Url(url) => {
                        use tauri_plugin_fs::FsExt;
                        let name = safe_name(&crate::keystore::file_name(url.as_str()).unwrap_or_else(|_| "file".into()));
                        let mut options = tauri_plugin_fs::OpenOptions::new();
                        options.read(true);
                        let file = app.fs().open(tauri_plugin_fs::FilePath::Url(url), options).map_err(|e| fail(0, format!("{name}: {e}")))?;
                        let size = file.metadata().map(|m| m.len()).map_err(|e| fail(0, format!("{name}: {e}")))?;
                        files.push(Outgoing { to: remote_join(&dest, &name), name, size, modified: 0, file });
                    }
                    #[cfg(not(target_os = "android"))]
                    tauri_plugin_fs::FilePath::Url(url) => return Err(fail(0, format!("can't open {url}"))),
                }
            }
        }
    }
    if files.is_empty() && folders.is_empty() {
        return Err(fail(0, "nothing to send"));
    }
    set_stopped(&window, false);
    let count = files.len();
    let result = async {
        for made in &folders {
            call_json(&host_id, "POST", "/api/fs/mkdir", json!({ "path": made })).await?;
        }
        let mut carried_on = 0usize;
        for (index, out) in files.iter_mut().enumerate() {
            let about = format!("path={}&size={}&modified={}", escape(&out.to), out.size, out.modified);
            // How much of this file an earlier, interrupted copy left there.
            let have = call(&host_id, "GET", &format!("/api/fs/part?{about}"), Vec::new(), None, Duration::from_secs(30)).await?.ok()?.json()?;
            let mut sent = have["offset"].as_u64().unwrap_or(0).min(out.size);
            if sent > 0 {
                carried_on += 1;
            }
            out.file.seek(SeekFrom::Start(sent)).map_err(|e| fail(0, format!("{}: {e}", out.name)))?;
            progress(&app, &window, &host_id, "up", &out.name, sent, out.size, index, count);
            while sent < out.size {
                if stopped(&window) {
                    return Err(fail(0, "stopped; what has arrived is kept, and sending it again carries on from there"));
                }
                let mut piece = Vec::with_capacity(CHUNK);
                (&mut out.file).take(CHUNK as u64).read_to_end(&mut piece).map_err(|e| fail(0, format!("{}: {e}", out.name)))?;
                if piece.is_empty() {
                    return Err(fail(0, format!("{} got shorter while it was being sent", out.name)));
                }
                let length = piece.len() as u64;
                let answer = call(&host_id, "POST", &format!("/api/fs/write?{about}&offset={sent}"), piece, Some("application/octet-stream"), Duration::from_secs(120)).await?;
                if answer.status == 409 {
                    // Out of step with the PC: it says where it stands.
                    if let Some(at) = answer.json().ok().and_then(|v| v["offset"].as_u64()).filter(|at| *at <= out.size && *at != sent) {
                        sent = at;
                        out.file.seek(SeekFrom::Start(sent)).map_err(|e| fail(0, format!("{}: {e}", out.name)))?;
                        continue;
                    }
                }
                answer.ok()?;
                sent += length;
                progress(&app, &window, &host_id, "up", &out.name, sent, out.size, index, count);
            }
            call_json(&host_id, "POST", "/api/fs/done", json!({ "path": out.to, "size": out.size, "modified": out.modified, "replace": false })).await?;
        }
        Ok(json!({ "files": count, "folders": folders.len(), "carriedOn": carried_on, "dest": dest }))
    }
    .await;
    match result {
        Ok(sent) => {
            let _ = app.emit("transfer", json!({ "hostId": host_id, "window": window, "dir": "up", "finished": true, "fm": true, "result": sent }));
            Ok(sent)
        }
        Err(e) => {
            let _ = app.emit("transfer", json!({ "hostId": host_id, "window": window, "dir": "up", "failed": e, "fm": true }));
            Err(e)
        }
    }
}

// ── fetching from the PC ────────────────────────────────────────────────────

/// Something chosen on the PC to fetch.
#[derive(Deserialize)]
pub struct Chosen {
    path: String,
    name: String,
    dir: bool,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    modified: u64,
}

/// One file to fetch: where it is on the PC, and where it goes here, as
/// folder names under the chosen folder and a file name.
#[cfg_attr(mobile, allow(dead_code))]
struct Incoming {
    from: String,
    under: Vec<String>,
    name: String,
    size: u64,
    modified: u64,
}

/// Lists what is to be fetched: `chosen`, and for a folder everything in it.
/// Every name is made safe to save under: the PC's names are not taken on
/// trust, and nothing can land outside the chosen folder.
async fn plan(host_id: &str, chosen: Vec<Chosen>) -> Result<(Vec<Incoming>, Vec<Vec<String>>), String> {
    let mut files = Vec::new();
    let mut folders: Vec<Vec<String>> = Vec::new();
    let mut waiting: Vec<(String, Vec<String>)> = Vec::new();
    for one in chosen {
        let name = safe_name(&one.name);
        if one.dir {
            folders.push(vec![name.clone()]);
            waiting.push((one.path, vec![name]));
        } else {
            files.push(Incoming { from: one.path, under: Vec::new(), name, size: one.size, modified: one.modified });
        }
    }
    while let Some((path, under)) = waiting.pop() {
        let listed = call(host_id, "GET", &format!("/api/fs/list?path={}", escape(&path)), Vec::new(), None, Duration::from_secs(60)).await?.ok()?.json()?;
        if listed["more"].as_bool().unwrap_or(false) {
            return Err(fail(0, format!("{path} holds too many files to fetch in one go")));
        }
        for entry in listed["entries"].as_array().into_iter().flatten() {
            let Some(given) = entry["name"].as_str() else { continue };
            let name = safe_name(given);
            let from = remote_join(&path, given);
            if entry["dir"].as_bool().unwrap_or(false) {
                let mut inner = under.clone();
                inner.push(name);
                if inner.len() > 40 {
                    return Err(fail(0, format!("{path} goes too many folders deep to fetch")));
                }
                folders.push(inner.clone());
                waiting.push((from, inner));
            } else {
                if files.len() >= MOST_FILES {
                    return Err(fail(0, format!("that is more than {MOST_FILES} files; fetch it in smaller pieces")));
                }
                files.push(Incoming {
                    from,
                    under: under.clone(),
                    name,
                    size: entry["size"].as_u64().unwrap_or(0),
                    modified: entry["modified"].as_u64().unwrap_or(0),
                });
            }
        }
    }
    Ok((files, folders))
}

/// Fetches one file's bytes from `got` onwards into `target`.
#[allow(clippy::too_many_arguments)]
async fn fetch(
    app: &AppHandle,
    window: &str,
    host_id: &str,
    file: &Incoming,
    target: &mut impl Write,
    mut got: u64,
    index: usize,
    count: usize,
) -> Result<(), String> {
    progress(app, window, host_id, "down", &file.name, got, file.size, index, count);
    while got < file.size {
        if stopped(window) {
            return Err(fail(0, "stopped; what has arrived is kept, and fetching it again carries on from there"));
        }
        let path = format!("/api/fs/read?path={}&offset={got}", escape(&file.from));
        let piece = call(host_id, "GET", &path, Vec::new(), None, Duration::from_secs(120)).await?.ok()?.body;
        if piece.is_empty() {
            return Err(fail(0, format!("{} got shorter on the PC while it was being fetched", file.name)));
        }
        if piece.len() as u64 > file.size - got {
            return Err(fail(0, format!("the PC sent more of {} than it said there was", file.name)));
        }
        target.write_all(&piece).map_err(|e| fail(0, format!("{}: {e}", file.name)))?;
        got += piece.len() as u64;
        progress(app, window, host_id, "down", &file.name, got, file.size, index, count);
    }
    target.flush().map_err(|e| fail(0, format!("{}: {e}", file.name)))
}

/// Fetches files and folders from the PC. Windows: into a folder chosen in
/// the system's dialog. Android: files only, each where the person chooses
/// to save it.
#[tauri::command]
pub async fn fs_download(app: AppHandle, window: tauri::WebviewWindow, host_id: String, items: Vec<Chosen>) -> Result<Value, String> {
    let window = window.label().to_string();
    if items.is_empty() {
        return Err(fail(0, "nothing chosen to fetch"));
    }
    #[cfg(desktop)]
    let into = {
        use tauri_plugin_dialog::DialogExt;
        let dialog = app.dialog().clone();
        let picked = tokio::task::spawn_blocking(move || dialog.file().set_title("Save what you fetch from the PC in…").blocking_pick_folder())
            .await
            .map_err(|e| fail(0, e))?;
        match picked.and_then(|folder| folder.into_path().ok()) {
            Some(folder) => folder,
            None => return Ok(json!({ "cancelled": true })),
        }
    };
    #[cfg(mobile)]
    if items.iter().any(|one| one.dir) {
        return Err(fail(0, "folders can be fetched with the Windows app; on a phone, choose the files"));
    }
    set_stopped(&window, false);
    let result = async {
        let (files, folders) = plan(&host_id, items).await?;
        let count = files.len();
        let mut carried_on = 0usize;
        #[cfg(desktop)]
        {
            for under in &folders {
                let folder = under.iter().fold(into.clone(), |at, name| at.join(name));
                std::fs::create_dir_all(&folder).map_err(|e| fail(0, format!("{}: {e}", folder.display())))?;
            }
            for (index, file) in files.iter().enumerate() {
                let folder = file.under.iter().fold(into.clone(), |at, name| at.join(name));
                let short: String = file.name.chars().take(180).collect();
                let part = folder.join(format!(".{short}.{}.owndesk-part", tag(file.size, file.modified)));
                // An earlier, interrupted fetch of this same file carries on.
                let have = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
                let have = if have <= file.size { have } else { 0 };
                if have > 0 {
                    carried_on += 1;
                }
                let mut target = std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(have == 0)
                    .open(&part)
                    .map_err(|e| fail(0, format!("{}: {e}", part.display())))?;
                target.seek(SeekFrom::Start(have)).map_err(|e| fail(0, format!("{}: {e}", file.name)))?;
                fetch(&app, &window, &host_id, file, &mut target, have, index, count).await?;
                if file.modified > 0 {
                    let _ = target.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(file.modified));
                }
                drop(target);
                // Never over a file that is already there.
                let saved = crate::transfer::unused_path(&folder, &file.name);
                std::fs::rename(&part, &saved).map_err(|e| fail(0, format!("{}: {e}", file.name)))?;
            }
            Ok(json!({ "files": count, "folders": folders.len(), "carriedOn": carried_on, "folder": into.display().to_string() }))
        }
        #[cfg(mobile)]
        {
            use tauri_plugin_dialog::DialogExt;
            use tauri_plugin_fs::FsExt;
            let _ = (&folders, &mut carried_on);
            let mut saved = 0usize;
            for (index, file) in files.iter().enumerate() {
                let dialog = app.dialog().clone();
                let suggested = file.name.clone();
                let chosen = tokio::task::spawn_blocking(move || dialog.file().set_file_name(suggested).blocking_save_file())
                    .await
                    .map_err(|e| fail(0, e))?;
                let Some(chosen) = chosen else { continue }; // skipped this one
                let mut options = tauri_plugin_fs::OpenOptions::new();
                options.read(false).write(true).truncate(true).create(true);
                let mut target = app.fs().open(chosen, options).map_err(|e| fail(0, format!("{}: {e}", file.name)))?;
                fetch(&app, &window, &host_id, file, &mut target, 0, index, count).await?;
                saved += 1;
            }
            Ok(json!({ "files": saved, "folders": 0, "carriedOn": 0, "folder": "" }))
        }
    }
    .await;
    match result {
        Ok(fetched) => {
            let _ = app.emit("transfer", json!({ "hostId": host_id, "window": window, "dir": "down", "finished": true, "fm": true, "result": fetched }));
            Ok(fetched)
        }
        Err(e) => {
            let _ = app.emit("transfer", json!({ "hostId": host_id, "window": window, "dir": "down", "failed": e, "fm": true }));
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_in_a_request_is_escaped() {
        assert_eq!(escape(r"C:\Users\A B\café & co"), "C%3A%5CUsers%5CA%20B%5Ccaf%C3%A9%20%26%20co");
        assert_eq!(escape("plain-name_1.txt~"), "plain-name_1.txt~");
    }

    #[test]
    fn names_on_the_pc_are_joined_with_one_backslash() {
        assert_eq!(remote_join(r"C:\", "a.txt"), r"C:\a.txt");
        assert_eq!(remote_join(r"C:\Users", "a.txt"), r"C:\Users\a.txt");
    }

    #[test]
    fn a_part_is_tagged_by_the_file_it_is_part_of() {
        assert_eq!(tag(10, 1_700_000_000), tag(10, 1_700_000_000));
        assert_ne!(tag(10, 1_700_000_000), tag(11, 1_700_000_000));
        assert_ne!(tag(10, 1_700_000_000), tag(10, 1_700_000_001));
    }

    #[test]
    fn a_folder_is_gathered_with_all_inside_it() {
        let dir = std::env::temp_dir().join(format!("owndesk-fm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Reports").join("2026")).unwrap();
        std::fs::write(dir.join("Reports").join("a.txt"), b"aaa").unwrap();
        std::fs::write(dir.join("Reports").join("2026").join("b.txt"), b"bbbbb").unwrap();
        let (mut files, mut folders) = (Vec::new(), Vec::new());
        gather(&dir.join("Reports"), r"D:\Inbox", &mut files, &mut folders).unwrap();
        folders.sort();
        assert_eq!(folders, [r"D:\Inbox\Reports", r"D:\Inbox\Reports\2026"]);
        let mut sent: Vec<(String, u64)> = files.iter().map(|f| (f.to.clone(), f.size)).collect();
        sent.sort();
        assert_eq!(sent, [(r"D:\Inbox\Reports\2026\b.txt".to_string(), 5), (r"D:\Inbox\Reports\a.txt".to_string(), 3)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
