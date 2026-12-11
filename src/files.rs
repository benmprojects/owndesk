//! The file manager's side on the PC: a paired device with the "browse files"
//! permission looks through the PC's folders, copies files and folders both
//! ways, and can make, rename and delete them.
//!
//! Like the clipboard and the files sent to Downloads (`transfer.rs`), this is
//! done in the signed-in person's session (under the service, by the window
//! helper), so the device reaches exactly what that person can reach and no
//! more. The caller has already checked the device's permissions and that it
//! has a session open.
//!
//! The API, all under the pinned HTTPS connection:
//!   GET  /api/fs/list                → the places to start from (drives, and
//!        the person's Desktop, Documents and Downloads)
//!   GET  /api/fs/list?path=P         → {path, parent, entries: [{name, dir,
//!        size, modified, hidden}], more}
//!   GET  /api/fs/read?path=P&offset=O → up to 4 MB of a file
//!   GET  /api/fs/part?path=P&size=S&modified=M → {offset}: how much of that
//!        file has already arrived here from an earlier, interrupted copy
//!   POST /api/fs/write?path=P&size=S&modified=M&offset=O (bytes) → the next
//!        part; it must start where the last one ended
//!   POST /api/fs/done {path, size, modified, replace} → the file is whole:
//!        {path} (another name if that one was taken and `replace` is false)
//!   POST /api/fs/mkdir {path}
//!   POST /api/fs/rename {path, name} → {path}
//!   POST /api/fs/delete {paths}      → to the Recycle Bin
//!
//! A file arrives under a name of its own (`.name.tag.owndesk-part`, where the
//! tag stands for the file's size and date), and takes its real name only
//! when it is whole. An interrupted copy of the same file carries on from
//! where it stopped.
//!
//! Paths are whole Windows paths on a lettered drive (`C:\Users\…`). Network
//! paths (`\\server\share`), device paths and anything with `..` in it are
//! refused. Nothing moves while the PC is at the lock or sign-in screen.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::transfer::{self, CHUNK, Reply};

/// The most entries of one folder sent in a reply.
const MOST_ENTRIES: usize = 5000;
/// The largest file received, as for files sent to Downloads.
const MAX_FILE: u64 = 16 << 30;
const HIDDEN: u32 = 0x2;
const SYSTEM: u32 = 0x4;

fn json_reply(status: u16, value: Value) -> Reply {
    (status, "application/json", value.to_string().into_bytes())
}

fn text_reply(status: u16, message: impl std::fmt::Display) -> Reply {
    (status, "text/plain; charset=utf-8", message.to_string().into_bytes())
}

/// The query of a request, with %XX escapes undone.
fn query(pq: &str) -> HashMap<String, String> {
    pq.split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_string(), unescape(v)))
        .collect()
}

/// One value from a request's query, unescaped.
pub fn query_value(pq: &str, key: &str) -> Option<String> {
    query(pq).remove(key)
}

fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(high), Some(low)) => {
                    out.push(high * 16 + low);
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Handles one request (method, path with query, body).
pub async fn handle(method: &str, pq: &str, body: Vec<u8>) -> Reply {
    let path = pq.split('?').next().unwrap_or(pq).to_string();
    let q = query(pq);
    let method = method.to_string();
    let work = tokio::task::spawn_blocking(move || -> Result<Reply> {
        if !transfer::on_normal_desktop() {
            bail!("the PC is at its lock or sign-in screen; files wait until it is signed in");
        }
        match (method.as_str(), path.as_str()) {
            ("GET", "/api/fs/list") => list(q.get("path").map(String::as_str).unwrap_or("")),
            ("GET", "/api/fs/read") => read(&q),
            ("GET", "/api/fs/part") => arrived(&q),
            ("POST", "/api/fs/write") => write(&q, &body),
            ("POST", "/api/fs/done") => done(&body),
            ("POST", "/api/fs/mkdir") => mkdir(&body),
            ("POST", "/api/fs/rename") => rename(&body),
            ("POST", "/api/fs/delete") => delete(&body),
            _ => Ok(text_reply(404, "not found")),
        }
    })
    .await;
    match work {
        Ok(Ok(reply)) => reply,
        Ok(Err(e)) => text_reply(409, format!("{e:#}")),
        Err(_) => text_reply(500, "the file manager stopped unexpectedly"),
    }
}

// ── paths ───────────────────────────────────────────────────────────────────

/// A path the device gave, checked: a whole path on a lettered drive, with
/// nothing in it that means somewhere else (`..`), a device (`NUL`, `\\.\`),
/// a network share, or another stream of a file (`name:stream`).
pub fn checked(given: &str) -> Result<PathBuf> {
    let text = given.trim().replace('/', "\\");
    let bytes = text.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || (bytes.len() > 2 && bytes[2] != b'\\') {
        bail!("\"{given}\" is not a path on one of the PC's drives");
    }
    let mut path = PathBuf::from(format!("{}:\\", (bytes[0] as char).to_ascii_uppercase()));
    for part in text[2..].split('\\').filter(|part| !part.is_empty()) {
        path.push(checked_name(part)?);
    }
    if path.as_os_str().len() > 1024 {
        bail!("that path is too long");
    }
    Ok(path)
}

/// One name within a path: not `.` or `..`, nothing Windows refuses or reads
/// as something else, not a device.
fn checked_name(name: &str) -> Result<&str> {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit());
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.ends_with(['.', ' '])
        || name.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
        || name.encode_utf16().count() > 255
        || device
    {
        bail!("\"{name}\" can't be used as a file or folder name");
    }
    Ok(name)
}

fn modified_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0)
}

// ── looking ─────────────────────────────────────────────────────────────────

/// One of the person's own folders (Desktop, Documents, Downloads).
fn known(folder: &windows::core::GUID) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{KNOWN_FOLDER_FLAG, SHGetKnownFolderPath};
    unsafe {
        let path = SHGetKnownFolderPath(folder, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let found = path.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(path.0 as *const _));
        found
    }
}

/// What kind of drive `root` ("C:\") is, in the words the viewer shows.
fn drive_kind(root: &str) -> (&'static str, bool) {
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows::core::PCWSTR;
    let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
    // 2 removable, 3 fixed, 4 network, 5 CD or DVD, 6 RAM disk.
    match unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) } {
        3 => ("Local disk", true),
        2 => ("Removable drive", false),
        4 => ("Network drive", false),
        5 => ("Disc drive", false),
        6 => ("RAM disk", false),
        _ => ("Drive", false),
    }
}

/// The places to start from.
fn places() -> Result<Reply> {
    use windows::Win32::Storage::FileSystem::GetLogicalDrives;
    use windows::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads};
    let mut entries = Vec::new();
    for (name, folder) in [("Desktop", &FOLDERID_Desktop), ("Documents", &FOLDERID_Documents), ("Downloads", &FOLDERID_Downloads)] {
        // Only where they sit on a lettered drive: a redirected folder on a
        // network share is reached through its drive letter, if it has one.
        if let Some(path) = known(folder).filter(|path| checked(&path.to_string_lossy()).is_ok()) {
            entries.push(json!({ "name": name, "path": path.to_string_lossy(), "kind": "folder" }));
        }
    }
    let drives = unsafe { GetLogicalDrives() };
    for letter in 0..26u8 {
        if drives & (1 << letter) != 0 {
            let root = format!("{}:\\", (b'A' + letter) as char);
            let (kind, _) = drive_kind(&root);
            entries.push(json!({ "name": format!("{kind} ({}:)", (b'A' + letter) as char), "path": root, "kind": "drive" }));
        }
    }
    Ok(json_reply(200, json!({ "path": "", "parent": null, "places": entries })))
}

fn list(path: &str) -> Result<Reply> {
    if path.trim().is_empty() {
        return places();
    }
    let folder = checked(path)?;
    let mut entries = Vec::new();
    let mut more = false;
    for entry in std::fs::read_dir(&folder).with_context(|| format!("{}", folder.display()))? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        // Files still arriving, and names this API would refuse anyway.
        if name.ends_with(".owndesk-part") || checked_name(&name).is_err() {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if entries.len() == MOST_ENTRIES {
            more = true;
            break;
        }
        entries.push(json!({
            "name": name,
            "dir": meta.is_dir(),
            "size": if meta.is_dir() { 0 } else { meta.len() },
            "modified": modified_secs(&meta),
            "hidden": meta.file_attributes() & (HIDDEN | SYSTEM) != 0,
        }));
    }
    let parent = folder.parent().map(|parent| parent.to_string_lossy().into_owned());
    Ok(json_reply(200, json!({ "path": folder.to_string_lossy(), "parent": parent.unwrap_or_default(), "entries": entries, "more": more })))
}

fn read(q: &HashMap<String, String>) -> Result<Reply> {
    let path = checked(q.get("path").map(String::as_str).unwrap_or(""))?;
    let offset: u64 = q.get("offset").and_then(|s| s.parse().ok()).unwrap_or(0);
    let mut file = std::fs::File::open(&path).with_context(|| format!("{}", path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("{} is not a file", path.display());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut piece = Vec::with_capacity(CHUNK);
    file.take(CHUNK as u64).read_to_end(&mut piece)?;
    Ok((200, "application/octet-stream", piece))
}

// ── receiving ───────────────────────────────────────────────────────────────

/// Where a file waits while it arrives: beside where it is going, under a
/// name that says which file it is a part of (by size and date), so only a
/// later copy of that same file carries on from it.
fn part_path(target: &Path, size: u64, modified: u64) -> Result<PathBuf> {
    let name = target.file_name().context("that path has no file name")?.to_string_lossy();
    // FNV-1a: small, and the same on every run.
    let mut tag: u32 = 0x811C_9DC5;
    for byte in format!("{size}:{modified}").bytes() {
        tag = (tag ^ byte as u32).wrapping_mul(0x0100_0193);
    }
    // Windows names stop at 255 characters; leave room for what is added.
    let short: String = name.chars().take(200).collect();
    Ok(target.with_file_name(format!(".{short}.{tag:08x}.owndesk-part")))
}

/// (the target, its part file, size, modified) from a request's query or body.
fn incoming(path: &str, size: Option<u64>, modified: Option<u64>) -> Result<(PathBuf, PathBuf, u64, u64)> {
    let target = checked(path)?;
    let size = size.context("the file's size is missing")?;
    if size > MAX_FILE {
        bail!("files over 16 GB can't be copied this way");
    }
    let modified = modified.unwrap_or(0);
    let part = part_path(&target, size, modified)?;
    Ok((target, part, size, modified))
}

fn number(q: &HashMap<String, String>, key: &str) -> Option<u64> {
    q.get(key).and_then(|s| s.parse().ok())
}

fn arrived(q: &HashMap<String, String>) -> Result<Reply> {
    let (_, part, size, _) = incoming(q.get("path").map(String::as_str).unwrap_or(""), number(q, "size"), number(q, "modified"))?;
    let have = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
    // A part longer than the file can't be a part of it: start again.
    Ok(json_reply(200, json!({ "offset": if have <= size { have } else { 0 } })))
}

fn write(q: &HashMap<String, String>, body: &[u8]) -> Result<Reply> {
    let (_, part, size, _) = incoming(q.get("path").map(String::as_str).unwrap_or(""), number(q, "size"), number(q, "modified"))?;
    let offset = number(q, "offset").unwrap_or(0);
    if body.len() > CHUNK || offset + body.len() as u64 > size {
        bail!("more was sent than the file was said to hold");
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(offset == 0)
        .open(&part)
        .with_context(|| format!("{}", part.display()))?;
    let have = file.metadata()?.len();
    if have != offset {
        // Out of step (a part was lost, or two copies at once): say where
        // this one stands, and the sender carries on from there.
        return Ok(json_reply(409, json!({ "offset": have })));
    }
    file.seek(SeekFrom::End(0))?;
    file.write_all(body)?;
    Ok(json_reply(200, json!({ "offset": have + body.len() as u64 })))
}

fn done(body: &[u8]) -> Result<Reply> {
    let request: Value = serde_json::from_slice(body).context("bad request")?;
    let (target, part, size, modified) =
        incoming(request["path"].as_str().unwrap_or(""), request["size"].as_u64(), request["modified"].as_u64())?;
    if size == 0 && !part.exists() {
        std::fs::File::create(&part).with_context(|| format!("{}", part.display()))?;
    }
    let have = std::fs::metadata(&part).with_context(|| format!("{} did not arrive", target.display()))?.len();
    if have != size {
        bail!("{} arrived incomplete ({have} of {size} bytes)", target.display());
    }
    let folder = target.parent().context("that path has no folder")?;
    let name = target.file_name().context("that path has no file name")?.to_string_lossy().into_owned();
    let replace = request["replace"].as_bool().unwrap_or(false);
    let saved = if target.exists() && !replace { transfer::unused_path(folder, &name) } else { target };
    if saved.is_dir() {
        bail!("{} is a folder", saved.display());
    }
    if modified > 0 {
        // Keep the file's own date, as copying it in Explorer would.
        if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&part) {
            let _ = file.set_modified(UNIX_EPOCH + Duration::from_secs(modified));
        }
    }
    std::fs::rename(&part, &saved).with_context(|| format!("{}", saved.display()))?;
    Ok(json_reply(200, json!({ "path": saved.to_string_lossy(), "size": size })))
}

// ── changing ────────────────────────────────────────────────────────────────

fn mkdir(body: &[u8]) -> Result<Reply> {
    let request: Value = serde_json::from_slice(body).context("bad request")?;
    let path = checked(request["path"].as_str().unwrap_or(""))?;
    // Making a folder that is already there is not a failure: copying a
    // folder into one of the same name fills it in.
    if !path.is_dir() {
        std::fs::create_dir(&path).with_context(|| format!("{}", path.display()))?;
    }
    Ok(json_reply(200, json!({ "path": path.to_string_lossy() })))
}

fn rename(body: &[u8]) -> Result<Reply> {
    let request: Value = serde_json::from_slice(body).context("bad request")?;
    let from = checked(request["path"].as_str().unwrap_or(""))?;
    let name = checked_name(request["name"].as_str().unwrap_or("").trim())?;
    let to = from.parent().context("a drive can't be renamed from here")?.join(name);
    // Windows names ignore case, so "Report" to "report" is the same file.
    if to.exists() && !to.to_string_lossy().eq_ignore_ascii_case(&from.to_string_lossy()) {
        bail!("there is already something called \"{name}\" there");
    }
    std::fs::rename(&from, &to).with_context(|| format!("{}", from.display()))?;
    Ok(json_reply(200, json!({ "path": to.to_string_lossy() })))
}

/// Moves files and folders to the Recycle Bin. Only on a local disk: other
/// drives have no Recycle Bin, and there Windows would delete for good.
fn delete(body: &[u8]) -> Result<Reply> {
    use windows::Win32::UI::Shell::{FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW, SHFileOperationW};
    use windows::core::PCWSTR;
    let request: Value = serde_json::from_slice(body).context("bad request")?;
    let mut paths = Vec::new();
    for given in request["paths"].as_array().context("nothing to delete")? {
        let path = checked(given.as_str().unwrap_or(""))?;
        if path.parent().is_none() {
            bail!("a whole drive can't be deleted");
        }
        let root = format!("{}\\", &path.to_string_lossy()[..2]);
        if !drive_kind(&root).1 {
            bail!("{} is on a drive with no Recycle Bin, so it is not deleted from here; delete it at the PC", path.display());
        }
        if !path.exists() {
            bail!("{} is not there any more", path.display());
        }
        paths.push(path);
    }
    if paths.is_empty() {
        bail!("nothing to delete");
    }
    // One string: each path ends with a null, and the list with another.
    let mut list: Vec<u16> = Vec::new();
    for path in &paths {
        list.extend(path.to_string_lossy().encode_utf16());
        list.push(0);
    }
    list.push(0);
    let mut operation = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(list.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let failed = unsafe { SHFileOperationW(&mut operation) };
    if failed != 0 || operation.fAnyOperationsAborted.as_bool() {
        bail!("Windows could not move that to the Recycle Bin (code {failed})");
    }
    Ok(json_reply(200, json!({ "deleted": paths.len() })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_paths_on_a_lettered_drive_are_taken() {
        assert_eq!(checked("c:/Users/someone/Documents").unwrap(), PathBuf::from(r"C:\Users\someone\Documents"));
        assert_eq!(checked(r"D:\").unwrap(), PathBuf::from(r"D:\"));
        assert_eq!(checked("D:").unwrap(), PathBuf::from(r"D:\"));
        for bad in [
            "",
            "Documents",
            r"\Windows",
            r"\\server\share\file.txt",
            r"\\?\C:\Windows",
            r"\\.\PhysicalDrive0",
            r"C:\Users\..\Windows",
            r"C:\Users\.\x",
            r"C:\file.txt:stream",
            r"C:\folder\NUL",
            r"C:\folder\com1.txt",
            r"C:\folder\name. ",
            "C:\\folder\\a\u{0007}b",
            r"C:relative",
            r"C:\what?",
        ] {
            assert!(checked(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn escapes_in_a_query_are_undone() {
        let q = query("/api/fs/list?path=C%3A%5CUsers%5CA%20B%5Ccaf%C3%A9&offset=7");
        assert_eq!(q["path"], "C:\\Users\\A B\\café");
        assert_eq!(q["offset"], "7");
        assert_eq!(unescape("100%"), "100%");
        assert_eq!(unescape("%zz"), "%zz");
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("owndesk-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn body(reply: Reply) -> Value {
        serde_json::from_slice(&reply.2).unwrap()
    }

    #[test]
    fn a_file_arrives_in_parts_and_an_interrupted_one_carries_on() {
        let dir = scratch("arrive");
        let target = dir.join("report.txt");
        let path = target.to_string_lossy().into_owned();
        let q = |offset: u64| HashMap::from([("path".to_string(), path.clone()), ("size".into(), "10".into()), ("modified".into(), "1700000000".into()), ("offset".into(), offset.to_string())]);
        assert_eq!(body(arrived(&q(0)).unwrap())["offset"], 0);
        assert_eq!(body(write(&q(0), b"hello").unwrap())["offset"], 5);
        // Interrupted: the next copy asks where it stands, and carries on.
        assert_eq!(body(arrived(&q(0)).unwrap())["offset"], 5);
        // A part sent out of step is not written; the reply says where it stands.
        let out_of_step = write(&q(7), b"abc").unwrap();
        assert_eq!((out_of_step.0, body(out_of_step)["offset"].as_u64()), (409, Some(5)));
        // Not whole yet: it can't take its name.
        assert!(done(json!({ "path": path, "size": 10, "modified": 1700000000u64 }).to_string().as_bytes()).is_err());
        assert!(!target.exists());
        assert_eq!(body(write(&q(5), b"world").unwrap())["offset"], 10);
        assert!(write(&q(10), b"!").is_err(), "more than the file holds");
        let saved = body(done(json!({ "path": path, "size": 10, "modified": 1700000000u64 }).to_string().as_bytes()).unwrap());
        assert_eq!(saved["path"], path);
        assert_eq!(std::fs::read(&target).unwrap(), b"helloworld");
        assert_eq!(modified_secs(&std::fs::metadata(&target).unwrap()), 1700000000);
        // The same name again, without replacing: it gets a name of its own.
        write(&q(0), b"HELLOWORLD").unwrap();
        let second = body(done(json!({ "path": path, "size": 10, "modified": 1700000000u64 }).to_string().as_bytes()).unwrap());
        assert_eq!(second["path"], dir.join("report (2).txt").to_string_lossy().as_ref());
        assert_eq!(std::fs::read(&target).unwrap(), b"helloworld");
        // Nothing is left behind, and a listing never shows parts.
        let listed = body(list(&dir.to_string_lossy()).unwrap());
        let names: Vec<&str> = listed["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"report.txt") && names.contains(&"report (2).txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folders_are_made_renamed_and_read() {
        let dir = scratch("change");
        let sub = dir.join("New folder");
        mkdir(json!({ "path": sub.to_string_lossy() }).to_string().as_bytes()).unwrap();
        mkdir(json!({ "path": sub.to_string_lossy() }).to_string().as_bytes()).unwrap(); // already there: fine
        assert!(sub.is_dir());
        std::fs::write(sub.join("a.txt"), b"0123456789").unwrap();
        let renamed = body(rename(json!({ "path": sub.to_string_lossy(), "name": "Reports" }).to_string().as_bytes()).unwrap());
        assert_eq!(renamed["path"], dir.join("Reports").to_string_lossy().as_ref());
        assert!(rename(json!({ "path": dir.join("Reports").to_string_lossy(), "name": r"..\elsewhere" }).to_string().as_bytes()).is_err());
        std::fs::create_dir(dir.join("Taken")).unwrap();
        assert!(rename(json!({ "path": dir.join("Reports").to_string_lossy(), "name": "Taken" }).to_string().as_bytes()).is_err());
        let file = dir.join("Reports").join("a.txt").to_string_lossy().into_owned();
        let piece = read(&HashMap::from([("path".to_string(), file.clone()), ("offset".into(), "4".into())])).unwrap();
        assert_eq!(piece.2, b"456789");
        assert!(read(&HashMap::from([("path".to_string(), dir.to_string_lossy().into_owned())])).is_err(), "a folder is not read as a file");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
