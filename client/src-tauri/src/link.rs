//! The link check (Phase 8): times the pinned HTTPS connection to a host, and
//! keeps the last link reports for each PC on this device (the viewer page
//! writes them; they hold figures, never keys or tokens).

use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::{err0, fail, net, session, store};

/// Reports kept per PC.
const KEEP: usize = 20;

/// Serialises writes to the reports file.
static FILE: Mutex<()> = Mutex::new(());

fn path() -> PathBuf {
    store::dir().join("link-reports.json")
}

fn load() -> serde_json::Map<String, Value> {
    std::fs::read(path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Times five connections to the host at the address in use, and says which
/// network that address is on.
#[tauri::command]
pub async fn link_probe(host_id: String) -> Result<Value, String> {
    let host = store::find_host(&host_id).map_err(err0)?;
    let address = session(&host.id).map(|(_, a)| a).or(host.last_address.clone()).ok_or_else(|| fail(0, "not connected"))?;
    let mut tries = Vec::new();
    let mut failures = 0;
    for _ in 0..5 {
        match net::time_hello(&address, host.port, &host.id).await {
            Ok((connect, tls, reply)) => tries.push((connect, tls, reply)),
            Err(_) => failures += 1,
        }
    }
    let median = |pick: fn(&(f64, f64, f64)) -> f64| {
        let mut values: Vec<f64> = tries.iter().map(pick).collect();
        values.sort_by(|a, b| a.total_cmp(b));
        values.get(values.len() / 2).map(|v| (v * 10.0).round() / 10.0)
    };
    Ok(json!({
        "address": address,
        "network": network_of(&address),
        "connect_ms": median(|t| t.0),
        "tls_ms": median(|t| t.1),
        "reply_ms": median(|t| t.2),
        "failures": failures,
    }))
}

/// "lan", "tailscale" or "internet", from an IP address.
pub fn network_of(address: &str) -> &'static str {
    let Ok(ip) = address.parse::<std::net::IpAddr>() else { return "internet" };
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            if a == 100 && (64..128).contains(&b) {
                "tailscale" // 100.64.0.0/10, the tailnet's range
            } else if v4.is_private() || v4.is_link_local() || v4.is_loopback() {
                "lan"
            } else {
                "internet"
            }
        }
        std::net::IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            if first == 0xfd7a {
                "tailscale" // fd7a:115c:a1e0::/48
            } else if (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80 || v6.is_loopback() {
                "lan"
            } else {
                "internet"
            }
        }
    }
}

/// Keeps a link report for a PC (the newest first, the last 20).
#[tauri::command]
pub fn save_link_report(host_id: String, report: Value) -> Result<(), String> {
    let text = report.to_string();
    if text.len() > 32 * 1024 {
        return Err(fail(400, "the report is too big"));
    }
    let _guard = FILE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = load();
    let list = all.entry(host_id).or_insert_with(|| json!([]));
    if let Some(items) = list.as_array_mut() {
        items.insert(0, report);
        items.truncate(KEEP);
    }
    let bytes = serde_json::to_vec_pretty(&Value::Object(all)).map_err(|e| fail(0, e))?;
    std::fs::write(path(), bytes).map_err(|e| fail(0, e))
}

/// The link reports kept for a PC, newest first.
#[tauri::command]
pub fn link_reports(host_id: String) -> Value {
    load().remove(&host_id).unwrap_or_else(|| json!([]))
}

#[cfg(test)]
mod tests {
    use super::network_of;

    #[test]
    fn networks() {
        assert_eq!(network_of("192.168.1.20"), "lan");
        assert_eq!(network_of("10.0.0.5"), "lan");
        assert_eq!(network_of("100.100.10.20"), "tailscale");
        assert_eq!(network_of("100.200.1.1"), "internet");
        assert_eq!(network_of("fd7a:115c:a1e0::1"), "tailscale");
        assert_eq!(network_of("8.8.8.8"), "internet");
    }
}
