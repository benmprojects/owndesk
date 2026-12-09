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
