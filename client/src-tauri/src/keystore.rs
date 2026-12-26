//! Android: seals the device key with an AES-256-GCM key that lives in the
//! Android Keystore and can't be read out of it (hardware-backed where the
//! phone supports it). The Kotlin side is `KeystorePlugin.kt` in the Android
//! project; see android/README in the client folder.

use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use tauri::Wry;
use tauri::plugin::{Builder, PluginHandle, TauriPlugin};

static HANDLE: OnceLock<PluginHandle<Wry>> = OnceLock::new();

#[derive(Serialize)]
struct Data {
    data: String,
}

#[derive(Deserialize)]
struct Reply {
    data: String,
}

pub fn plugin() -> TauriPlugin<Wry> {
    Builder::<Wry>::new("keystore")
        .setup(|_app, api| {
            let handle = api.register_android_plugin("io.github.benmprojects.owndesk", "KeystorePlugin")?;
            let _ = HANDLE.set(handle);
            Ok(())
        })
        .build()
}

fn call(command: &str, data: &[u8]) -> Result<Vec<u8>> {
    let handle = HANDLE.get().ok_or_else(|| anyhow!("the Android Keystore is not ready yet"))?;
    let reply: Reply = handle
        .run_mobile_plugin(command, Data { data: crate::store::b64(data) })
        .map_err(|e| anyhow!("Android Keystore: {e}"))?;
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(reply.data)
        .map_err(|_| anyhow!("Android Keystore sent back bad data"))
}

pub fn wrap(data: &[u8]) -> Result<Vec<u8>> {
    call("wrap", data)
}

pub fn unwrap(data: &[u8]) -> Result<Vec<u8>> {
    call("unwrap", data)
}

/// The display name of a file chosen in the file picker (a content:// address).
pub fn file_name(uri: &str) -> Result<String> {
    let handle = HANDLE.get().ok_or_else(|| anyhow!("the app is not ready yet"))?;
    let reply: Reply = handle
        .run_mobile_plugin("fileName", Data { data: uri.to_string() })
        .map_err(|e| anyhow!("could not read the file's name: {e}"))?;
    Ok(reply.data)
}

/// Light or dark status and navigation bars, behind a page of that colour.
pub fn system_bars(dark: bool) -> Result<()> {
    let handle = HANDLE.get().ok_or_else(|| anyhow!("the app is not ready yet"))?;
    let _: serde_json::Value = handle
        .run_mobile_plugin("systemBars", Data { data: if dark { "dark" } else { "light" }.to_string() })
        .map_err(|e| anyhow!("could not colour the system bars: {e}"))?;
    Ok(())
}

fn ask(command: &str, data: String) -> Result<String> {
    let handle = HANDLE.get().ok_or_else(|| anyhow!("the app is not ready yet"))?;
    let reply: Reply = handle.run_mobile_plugin(command, Data { data }).map_err(|e| anyhow!("{command}: {e}"))?;
    Ok(reply.data)
}

/// Phone host: asks the person holding the phone to allow a device ("allow",
/// "deny" or "timeout"). Blocks until they answer or `timeout_secs` pass.
pub fn ask_consent(device: &str, control: bool, timeout_secs: u32) -> Result<String> {
    ask("askConsent", serde_json::json!({ "device": device, "control": control, "timeout": timeout_secs }).to_string())
}

/// Phone host: starts (with this notification text) or stops the foreground
/// service that keeps the app running while the host is on.
pub fn host_service(on: bool, text: &str) -> Result<()> {
    ask("hostService", serde_json::json!({ "on": on, "text": text }).to_string()).map(|_| ())
}

/// The phone's IPv4 addresses by network, as JSON [{name, ip}].
pub fn addresses() -> Result<String> {
    ask("addresses", String::new())
}

/// The phone's own name (Settings > About phone), or its model.
pub fn device_info() -> Result<String> {
    ask("deviceInfo", String::new())
}

/// Battery: "batteryStatus" (restricted or unrestricted) or "askBattery" (shows Android's prompt).
pub fn battery(command: &str) -> Result<String> {
    ask(command, String::new())
}

/// Phone host: hands the Android side the local link's port and token.
pub fn bridge_connect(port: u16, token: &str) -> Result<()> {
    ask("bridgeConnect", serde_json::json!({ "port": port, "token": token }).to_string()).map(|_| ())
}

/// Whether what is on the phone's clipboard is marked as a password or the
/// like (Android's "sensitive" flag, which password managers set).
pub fn copied_private() -> Result<bool> {
    ask("copiedPrivate", String::new()).map(|answer| answer == "yes")
}

/// Puts text on the phone's clipboard with that mark, so Android doesn't show
/// it in the preview.
pub fn copy_private(text: &str) -> Result<()> {
    ask("copyPrivate", text.to_string()).map(|_| ())
}

/// Opens Android's Accessibility settings or OwnDesk's App info.
pub fn open_settings(which: &str) -> Result<()> {
    ask("openSettings", which.to_string()).map(|_| ())
}

/// The phone's picture and control state (JSON from PhoneState.kt).
pub fn phone_state() -> Result<String> {
    ask("phoneState", String::new())
}

/// Phone host: shows Android's prompt to allow capturing the phone's sound.
pub fn ask_sound() -> Result<String> {
    ask("askSound", String::new())
}

/// Hands a downloaded update to Android's installer. Answers "allow" if the
/// person first has to let OwnDesk install apps (the settings page opens).
pub fn install_apk(path: &str) -> Result<String> {
    ask("installApk", path.to_string())
}

/// The company lock's device admin: "on" (shows Android's prompt to make
/// OwnDesk a device admin), "off" (lets go of it) or "status" ("active" or
/// "inactive"). An active device admin can't be uninstalled until it is
/// switched off in Settings.
pub fn device_admin(what: &str) -> Result<String> {
    ask("deviceAdmin", what.to_string())
}

/// Android's API level (30 is Android 11).
pub fn sdk() -> Result<u32> {
    ask("sdk", String::new())?.trim().parse().map_err(|_| anyhow!("unknown Android version"))
}
