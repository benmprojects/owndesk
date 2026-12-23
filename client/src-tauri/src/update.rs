//! Updates, from the project's GitHub releases.
//!
//! Each release carries `update.json` (the version, release notes, and one
//! file per platform with its SHA-256) and `update.json.sig`, an Ed25519
//! signature of that file made when the release was built. The matching
//! public key is compiled into the app (`update-key.txt`), so only a release
//! signed with the project's key is ever offered or installed, whatever
//! server answers. The download goes to a folder other users of the device
//! can't write to, and is checked against the signed SHA-256 when it arrives
//! and again just before it is installed.
//!
//! Windows runs the new installer (Windows asks for administrator approval).
//! Android hands the new APK to the system installer, which asks first.
//! Linux has two kinds of build, and each updates its own way: an AppImage
//! is one file, replaced where it is; a .deb is installed with `dpkg`, which
//! asks for an administrator's password (through polkit).
//!
//! A build without a key (an empty `update-key.txt`) has no updater.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter};

/// Where the latest release's files are.
const RELEASES: &str = "https://github.com/benmprojects/owndesk/releases/latest/download";
/// The release signing key's public half (base64 of the 32 bytes), or empty.
const KEY: &str = include_str!("../update-key.txt");

/// Which of a release's files is this device's.
fn platform() -> &'static str {
    if cfg!(windows) {
        if cfg!(target_arch = "aarch64") { "windows-arm64" } else { "windows-x64" }
    } else if cfg!(target_os = "android") {
        "android-arm64"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        // An AppImage says where it is; anything else was installed from the .deb.
        if std::env::var_os("APPIMAGE").is_some() { "linux-x64-appimage" } else { "linux-x64-deb" }
    } else {
        "none"
    }
}

/// The manifest and its signature are small; a file is an installer.
const MAX_MANIFEST: u64 = 256 << 10;
const MAX_FILE: u64 = 512 << 20;

#[derive(Deserialize, Clone, Debug)]
struct File {
    url: String,
    /// Lowercase hex.
    sha256: String,
    size: u64,
}

#[derive(Deserialize, Clone, Debug)]
struct Manifest {
    version: String,
    #[serde(default)]
    notes: String,
    files: HashMap<String, File>,
}

fn public_key() -> Option<Vec<u8>> {
    let key = base64::engine::general_purpose::STANDARD.decode(KEY.trim()).ok()?;
    (key.len() == 32).then_some(key)
}

fn fetch(url: &str, limit: u64) -> Result<Vec<u8>> {
    let reply = ureq::get(url).timeout(std::time::Duration::from_secs(30)).call().map_err(|e| match e {
        ureq::Error::Status(404, _) => anyhow!("there is no release to update from yet"),
        ureq::Error::Status(code, _) => anyhow!("the update server answered {code}"),
        other => anyhow!("could not reach the update server: {other}"),
    })?;
    let mut body = Vec::new();
    reply.into_reader().take(limit + 1).read_to_end(&mut body)?;
    if body.len() as u64 > limit {
        bail!("the update server sent too much");
    }
    Ok(body)
}

/// The latest release's manifest, if it is signed with `key`.
fn manifest(base: &str, key: &[u8]) -> Result<Manifest> {
    let text = fetch(&format!("{base}/update.json"), MAX_MANIFEST)?;
    let signature = fetch(&format!("{base}/update.json.sig"), 1024)?;
    let signature = base64::engine::general_purpose::STANDARD
        .decode(String::from_utf8_lossy(&signature).trim())
        .map_err(|_| anyhow!("the update's signature is unreadable"))?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(&text, &signature)
        .map_err(|_| anyhow!("the update is not signed with OwnDesk's key, so it was refused"))?;
    serde_json::from_slice(&text).context("the update's description is malformed")
}

/// "1.4.0" as numbers, for comparing. Anything after a `-` or `+` is ignored.
fn numbers(version: &str) -> Vec<u64> {
    version
        .trim()
        .trim_start_matches('v')
        .split(['-', '+'])
        .next()
        .unwrap_or("")
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

fn newer(offered: &str, current: &str) -> bool {
    let (mut a, mut b) = (numbers(offered), numbers(current));
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
}

/// Downloads `file` to `to`, and keeps it only if it is the signed file.
fn download(file: &File, to: &Path, mut progress: impl FnMut(u64, u64)) -> Result<()> {
    if file.size > MAX_FILE {
        bail!("the update is unexpectedly large");
    }
    let reply = ureq::get(&file.url).call().map_err(|e| anyhow!("could not download the update: {e}"))?;
    let mut reader = reply.into_reader().take(file.size + 1);
    let part = to.with_extension("part");
    // Always a new file: never one (or a link) that was already there.
    let _ = std::fs::remove_file(&part);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(target_os = "linux")]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(&part).with_context(|| format!("could not write {}", part.display()))?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0u8; 64 << 10];
    let mut done = 0u64;
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        out.write_all(&buffer[..n])?;
        done += n as u64;
        progress(done.min(file.size), file.size);
    }
    out.sync_all().ok();
    drop(out);
    if !file.is(done, hash) {
        let _ = std::fs::remove_file(&part);
        bail!("the download does not match the signed update, so it was thrown away");
    }
    let _ = std::fs::remove_file(to);
    std::fs::rename(&part, to).context("could not keep the downloaded update")?;
    Ok(())
}

impl File {
    /// Whether what was read is this file.
    fn is(&self, size: u64, hash: ring::digest::Context) -> bool {
        let digest: String = hash.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect();
        size == self.size && digest.eq_ignore_ascii_case(self.sha256.trim())
    }

    /// Checks a copy on disk against the signed update, just before it is used.
    fn check(&self, path: &Path) -> Result<()> {
        let mut reader = std::fs::File::open(path).with_context(|| format!("could not read {}", path.display()))?;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut buffer = vec![0u8; 64 << 10];
        let mut size = 0u64;
        loop {
            let n = reader.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
            size += n as u64;
        }
        if !self.is(size, hash) {
            drop(reader);
            let _ = std::fs::remove_file(path);
            bail!("the downloaded update was changed before it could be installed, so it was thrown away");
        }
        Ok(())
    }
}

fn err(e: anyhow::Error) -> String {
    format!("{e:#}")
}

/// The app's version and whether this build can update, without asking anyone.
#[tauri::command]
pub fn update_version() -> Value {
    json!({ "current": env!("CARGO_PKG_VERSION"), "configured": public_key().is_some() })
}

/// What the app shows: its version, and the update on offer if there is one.
#[tauri::command]
pub async fn update_check() -> Result<Value, String> {
    let current = env!("CARGO_PKG_VERSION");
    let Some(key) = public_key() else {
        return Ok(json!({ "current": current, "configured": false }));
    };
    let latest = tauri::async_runtime::spawn_blocking(move || manifest(RELEASES, &key))
        .await
        .map_err(|e| e.to_string())?
        .map_err(err)?;
    let file = latest.files.get(platform());
    let available = newer(&latest.version, current) && file.is_some();
    Ok(json!({
        "current": current,
        "configured": true,
        "latest": latest.version,
        "available": available,
        "notes": latest.notes,
        "size": file.map(|f| f.size),
    }))
}

/// Where an update is downloaded to. On Windows and Android the usual place
/// for passing files is this user's or this app's own; on Linux `/tmp` is
/// everyone's, so the app's data folder is used.
#[cfg(not(target_os = "linux"))]
fn updates_dir(app: &AppHandle) -> Result<PathBuf> {
    use tauri::Manager;
    // Android's installer can only be handed a file from the app's cache.
    let base = if cfg!(target_os = "android") { app.path().app_cache_dir().ok() } else { None };
    let dir = base.unwrap_or_else(std::env::temp_dir).join("owndesk-update");
    std::fs::create_dir_all(&dir).with_context(|| format!("could not make {}", dir.display()))?;
    Ok(dir)
}

#[cfg(target_os = "linux")]
fn updates_dir(_app: &AppHandle) -> Result<PathBuf> {
    private_dir(&crate::store::dir().join("updates"))
}

/// Makes a folder only this user can open.
#[cfg(target_os = "linux")]
fn private_dir(dir: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let problem = || format!("could not make a private folder for the update ({})", dir.display());
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).with_context(problem)?;
    if !std::fs::symlink_metadata(dir).with_context(problem)?.is_dir() {
        bail!(problem());
    }
    // It may have been there already. Only its owner can do this.
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).with_context(problem)?;
    Ok(dir.to_path_buf())
}

/// Downloads the update, checks it, and starts installing it. On Windows the
/// app closes so the installer can replace it.
#[tauri::command]
pub async fn update_install(app: AppHandle) -> Result<Value, String> {
    let key = public_key().ok_or("this build has no updater")?;
    let dir = updates_dir(&app).map_err(err)?;
    let events = app.clone();
    let (version, path, file) = tauri::async_runtime::spawn_blocking(move || -> Result<(String, PathBuf, File)> {
        // Ask again rather than trust what the page was told.
        let latest = manifest(RELEASES, &key)?;
        if !newer(&latest.version, env!("CARGO_PKG_VERSION")) {
            bail!("OwnDesk is already up to date");
        }
        let file = latest.files.get(platform()).ok_or_else(|| anyhow!("this release has no build for this device"))?;
        if !file.url.starts_with("https://") {
            bail!("the update's address is not secure");
        }
        let ending = match platform() {
            "windows-x64" | "windows-arm64" => "msi",
            "linux-x64-appimage" => "AppImage",
            "linux-x64-deb" => "deb",
            _ => "apk",
        };
        let name = format!("OwnDesk_{}.{ending}", latest.version);
        let path = dir.join(name);
        let mut last = 0u64;
        download(file, &path, |done, total| {
            // A progress event every 1% or so.
            if done == total || done - last > total / 100 {
                last = done;
                let _ = events.emit("update-progress", json!({ "done": done, "total": total }));
            }
        })?;
        file.check(&path)?;
        let file = file.clone();
        Ok((latest.version, path, file))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)?;
    install(&app, &path, &file).map_err(err)?;
    Ok(json!({ "version": version }))
}

#[cfg(windows)]
fn install(app: &AppHandle, installer: &Path, _file: &File) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // Install, then open the app again. The installer asks for administrator
    // approval itself; this app closes so its files can be replaced.
    let again = std::env::current_exe()?;
    std::process::Command::new("cmd")
        .raw_arg(format!(
            "/C \"msiexec /i \"{}\" /passive /norestart && start \"\" \"{}\"\"",
            installer.display(),
            again.display()
        ))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("could not start the installer")?;
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(800));
        app.exit(0);
    });
    Ok(())
}

/// Test builds only: installs an APK already on the phone through the same
/// path an update takes, so the installer can be tried without publishing a
/// release. A release build refuses.
#[cfg(target_os = "android")]
#[tauri::command]
pub fn update_install_file(path: String) -> Result<String, String> {
    if !cfg!(debug_assertions) {
        return Err("only in test builds".into());
    }
    crate::keystore::install_apk(&path).map_err(|e| format!("{e:#}"))
}

#[cfg(target_os = "android")]
fn install(_app: &AppHandle, installer: &Path, _file: &File) -> Result<()> {
    match crate::keystore::install_apk(&installer.display().to_string())?.as_str() {
        "allow" => bail!("Allow OwnDesk to install updates in the settings page that just opened, then choose Update again."),
        _ => Ok(()),
    }
}

/// Linux. An AppImage is one file: the new one takes the old one's place and
/// is started. A .deb goes to `dpkg` through `pkexec`, which asks for an
/// administrator's password in the desktop's own dialog; the app reopens when
/// that has worked, and stays as it is if the password is not given.
#[cfg(target_os = "linux")]
fn install(app: &AppHandle, installer: &Path, file: &File) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let reopen = |app: &AppHandle, program: &Path| {
        let _ = std::process::Command::new(program).spawn();
        let app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(800));
            app.exit(0);
        });
    };
    if let Some(running) = std::env::var_os("APPIMAGE").map(PathBuf::from) {
        // Beside the old file first, so the swap is one step on one disk.
        let fresh = running.with_extension("AppImage.new");
        let _ = std::fs::remove_file(&fresh);
        std::fs::copy(installer, &fresh).with_context(|| format!("could not write beside {}", running.display()))?;
        file.check(&fresh)?; // the copy, which is what will run
        std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&fresh, &running).with_context(|| format!("could not replace {}", running.display()))?;
        let _ = std::fs::remove_file(installer);
        reopen(app, &running);
        return Ok(());
    }
    let has_pkexec = std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("pkexec").is_file()));
    if !has_pkexec {
        bail!("The update is saved as {0}. Install it with: sudo dpkg -i {0}", installer.display());
    }
    file.check(installer)?;
    let (app, installer, again) = (app.clone(), installer.to_path_buf(), std::env::current_exe()?);
    std::thread::spawn(move || {
        let installed = std::process::Command::new("pkexec").arg("dpkg").arg("-i").arg(&installer).status();
        if installed.is_ok_and(|status| status.success()) {
            let _ = std::fs::remove_file(&installer);
            reopen(&app, &again);
        }
    });
    Ok(())
}

#[cfg(not(any(windows, target_os = "android", target_os = "linux")))]
fn install(_app: &AppHandle, _installer: &Path, _file: &File) -> Result<()> {
    bail!("updates are not available on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    #[test]
    fn versions_compare_as_numbers() {
        assert!(newer("0.10.0", "0.9.9"));
        assert!(newer("v1.0.0", "0.99.0"));
        assert!(newer("0.2", "0.1.9"));
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.2.0"));
        assert!(!newer("0.2.0-beta", "0.2.0"));
    }

    /// A stand-in for the release page: serves the given files once each or more.
    fn serve(files: Vec<(&'static str, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut line = String::new();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let _ = reader.read_line(&mut line);
                let path = line.split(' ').nth(1).unwrap_or("").to_string();
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                        break;
                    }
                }
                match files.iter().find(|(name, _)| path == format!("/{name}")) {
                    Some((_, body)) => {
                        let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                        let _ = stream.write_all(body);
                    }
                    None => {
                        let _ = write!(stream, "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                    }
                }
            }
        });
        base
    }

    fn key_pair() -> (ring::signature::Ed25519KeyPair, Vec<u8>) {
        use ring::signature::KeyPair;
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let public = pair.public_key().as_ref().to_vec();
        (pair, public)
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn a_signed_release_is_accepted_and_downloaded() {
        let (pair, public) = key_pair();
        let installer = vec![7u8; 300_000];
        let files_base = serve(vec![("app.msi", installer.clone())]);
        let text = json!({
            "version": "9.9.9",
            "notes": "Test release",
            "files": { "windows-x64": { "url": format!("{files_base}/app.msi"), "sha256": sha256_hex(&installer), "size": installer.len() } },
        })
        .to_string()
        .into_bytes();
        let signature = base64::engine::general_purpose::STANDARD.encode(pair.sign(&text).as_ref()).into_bytes();
        let base = serve(vec![("update.json", text), ("update.json.sig", signature)]);

        let latest = manifest(&base, &public).expect("a correctly signed manifest");
        assert_eq!(latest.version, "9.9.9");
        assert!(newer(&latest.version, env!("CARGO_PKG_VERSION")));

        let to = std::env::temp_dir().join(format!("owndesk-update-test-{}.msi", std::process::id()));
        let mut last = (0, 0);
        download(&latest.files["windows-x64"], &to, |done, total| last = (done, total)).expect("the signed file");
        assert_eq!(std::fs::read(&to).unwrap(), installer);
        assert_eq!(last, (300_000, 300_000));

        // Swapped after it was downloaded: noticed, and thrown away.
        let file = &latest.files["windows-x64"];
        file.check(&to).expect("the same file still");
        std::fs::write(&to, vec![8u8; 300_000]).unwrap();
        let refused = file.check(&to).unwrap_err().to_string();
        assert!(refused.contains("was changed"), "{refused}");
        assert!(!to.exists());
    }

    /// On Linux someone else could have made the folder, or a link, first.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_folder_for_updates_is_this_users_alone() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let base = std::env::temp_dir().join(format!("owndesk-private-test-{}", std::process::id()));
        std::fs::create_dir_all(base.join("open")).unwrap();
        std::fs::set_permissions(base.join("open"), std::fs::Permissions::from_mode(0o777)).unwrap();
        for name in ["new", "open"] {
            let dir = private_dir(&base.join(name)).unwrap();
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700, "{name}");
        }
        symlink(base.join("open"), base.join("link")).unwrap();
        assert!(private_dir(&base.join("link")).is_err());

        // A link waiting where the download goes is replaced, not followed.
        let body = vec![5u8; 1000];
        let url = format!("{}/app.deb", serve(vec![("app.deb", body.clone())]));
        let file = File { url, sha256: sha256_hex(&body), size: 1000 };
        std::fs::write(base.join("victim"), b"untouched").unwrap();
        symlink(base.join("victim"), base.join("new/app.part")).unwrap();
        download(&file, &base.join("new/app.deb"), |_, _| {}).unwrap();
        assert_eq!(std::fs::read(base.join("victim")).unwrap(), b"untouched");
        assert_eq!(std::fs::read(base.join("new/app.deb")).unwrap(), body);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_release_signed_by_someone_else_is_refused() {
        let (pair, _) = key_pair();
        let (_, other_public) = key_pair();
        let text = br#"{"version":"9.9.9","files":{}}"#.to_vec();
        let signature = base64::engine::general_purpose::STANDARD.encode(pair.sign(&text).as_ref()).into_bytes();
        let base = serve(vec![("update.json", text), ("update.json.sig", signature)]);
        let refused = manifest(&base, &other_public).unwrap_err().to_string();
        assert!(refused.contains("not signed with OwnDesk's key"), "{refused}");
    }

    #[test]
    fn a_changed_manifest_or_file_is_refused() {
        let (pair, public) = key_pair();
        let text = br#"{"version":"9.9.9","files":{}}"#.to_vec();
        let signature = base64::engine::general_purpose::STANDARD.encode(pair.sign(&text).as_ref()).into_bytes();
        let tampered = br#"{"version":"9.9.8","files":{}}"#.to_vec();
        let base = serve(vec![("update.json", tampered), ("update.json.sig", signature)]);
        assert!(manifest(&base, &public).is_err());

        let real = vec![1u8; 5000];
        let swapped = vec![2u8; 5000];
        let files = serve(vec![("app.apk", swapped)]);
        let file = File { url: format!("{files}/app.apk"), sha256: sha256_hex(&real), size: 5000 };
        let to = std::env::temp_dir().join(format!("owndesk-update-test-tampered-{}.apk", std::process::id()));
        let refused = download(&file, &to, |_, _| {}).unwrap_err().to_string();
        assert!(refused.contains("does not match"), "{refused}");
        assert!(!to.exists());
    }
}
