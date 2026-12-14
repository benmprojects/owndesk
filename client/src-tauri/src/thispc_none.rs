//! "This PC" on a desktop that is not Windows: there is no Windows host to
//! manage. (On Linux the computer is offered through the host that runs in
//! the app itself, as on a phone; see `phonehost`.)

use serde_json::{Value, json};

#[tauri::command]
pub async fn pc_status() -> Value {
    json!({ "included": false, "service": "absent", "app_version": env!("CARGO_PKG_VERSION") })
}

#[tauri::command]
pub async fn pc_do(request: Value) -> Result<Value, String> {
    let _ = request;
    Err("0 The Windows host can only be managed on Windows.".into())
}
