//! The local link to the Android side (Bridge.kt): H.264 video and the
//! phone's state come in; commands and the viewer's input go out.
//!
//! On Linux there is no other side to link to: the same commands are carried
//! out in this program (`linuxside.rs`), which hands its pictures and events
//! straight to the same queues.
//!
//! A TCP connection on 127.0.0.1 that only the app itself can open: Android
//! is handed the port and a one-time token through the app's own plugin, and
//! the first message must be that token.
//!
//! Message framing: 1 byte type, 4 bytes big-endian length, payload.
//!   0 hello (in): the token · 1 json (both ways) · 2 video (in): 8 bytes
//!   presentation time in µs, 1 byte keyframe flag, then one access unit ·
//!   3 sound (in): 8 bytes presentation time in µs, then one Opus packet.

use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc};

/// One encoded picture from the phone.
pub struct Frame {
    pub pts_us: u64,
    pub key: bool,
    pub data: bytes::Bytes,
}

struct Links {
    frames: broadcast::Sender<Arc<Frame>>,
    sound: broadcast::Sender<bytes::Bytes>,
    events: broadcast::Sender<Value>,
}

fn links() -> &'static Links {
    static LINKS: OnceLock<Links> = OnceLock::new();
    LINKS.get_or_init(|| Links { frames: broadcast::channel(64).0, sound: broadcast::channel(64).0, events: broadcast::channel(32).0 })
}

static OUT: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>> = Mutex::new(None);
/// Why the Android side isn't connected, if it isn't (for the This phone page).
static PROBLEM: Mutex<Option<String>> = Mutex::new(None);

fn problem(why: Option<String>) {
    *PROBLEM.lock().unwrap_or_else(|e| e.into_inner()) = why;
}

/// Whether the Android side (video, input) is connected, and if not, why.
pub fn status() -> Value {
    let connected = cfg!(target_os = "linux") || OUT.lock().unwrap_or_else(|e| e.into_inner()).is_some();
    let why = PROBLEM.lock().unwrap_or_else(|e| e.into_inner()).clone();
    use std::sync::atomic::Ordering::Relaxed;
    json!({
        "connected": connected,
        "why": if connected { None } else { why.or(Some("not started".into())) },
        "sent": SENT.load(Relaxed),
        "written": WRITTEN.load(Relaxed),
        "dropped": DROPPED.load(Relaxed),
        "connections": CONNECTIONS.load(Relaxed),
    })
}
static STATE: Mutex<Option<Value>> = Mutex::new(None);
static STARTED: OnceLock<()> = OnceLock::new();
static SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static WRITTEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CONNECTIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Encoded pictures, as the phone makes them.
pub fn frames() -> broadcast::Receiver<Arc<Frame>> {
    links().frames.subscribe()
}

/// Opus packets (20 ms each) of the phone's sound, while it is on.
pub fn sound() -> broadcast::Receiver<bytes::Bytes> {
    links().sound.subscribe()
}

/// The phone's state ({"t":"phone",…}) and notices ({"t":"notice","s":…}).
pub fn events() -> broadcast::Receiver<Value> {
    links().events.subscribe()
}

/// The phone's latest state, if the Android side has said.
pub fn state() -> Value {
    #[cfg(target_os = "linux")]
    return super::linuxside::state();
    #[cfg(not(target_os = "linux"))]
    STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| json!({ "t": "phone", "mode": "unknown", "bridge": status() }))
}

/// A picture from this computer's own side (Linux).
#[cfg(target_os = "linux")]
pub(super) fn deliver_frame(pts_us: u64, key: bool, data: Vec<u8>) {
    let _ = links().frames.send(Arc::new(Frame { pts_us, key, data: data.into() }));
}

/// One Opus packet (20 ms) of this computer's own sound (Linux).
#[cfg(target_os = "linux")]
pub(super) fn deliver_sound(packet: Vec<u8>) {
    let _ = links().sound.send(packet.into());
}

/// An event from this computer's own side (Linux), as the Android side sends them.
#[cfg(target_os = "linux")]
pub(super) fn deliver_event(event: Value) {
    let _ = links().events.send(event);
}

/// Sends a command to the Android side ({"op": …}).
pub fn send(message: &Value) {
    // Linux: carried out here and now.
    #[cfg(target_os = "linux")]
    if true {
        SENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return super::linuxside::handle(message);
    }
    let text = message.to_string().into_bytes();
    let mut packet = Vec::with_capacity(5 + text.len());
    packet.push(1);
    packet.extend_from_slice(&(text.len() as u32).to_be_bytes());
    packet.extend_from_slice(&text);
    use std::sync::atomic::Ordering::Relaxed;
    match OUT.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(out) if out.send(packet).is_ok() => SENT.fetch_add(1, Relaxed),
        _ => DROPPED.fetch_add(1, Relaxed),
    };
}

/// Opens the link (once per run of the app) and hands Android its address.
pub async fn start() {
    if STARTED.set(()).is_err() || cfg!(target_os = "linux") {
        return;
    }
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
        Ok(listener) => listener,
        Err(e) => {
            problem(Some(format!("could not open the local link: {e}")));
            return;
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    let token = super::store::b64(&super::store::random_bytes::<24>());
    let expected = token.clone();
    tokio::spawn(async move {
        loop {
            let Ok((socket, peer)) = listener.accept().await else { continue };
            if !peer.ip().is_loopback() {
                continue;
            }
            let expected = expected.clone();
            tokio::spawn(async move {
                if let Err(e) = serve(socket, &expected).await {
                    problem(Some(format!("the link dropped: {e}")));
                }
            });
        }
    });
    // Ask the Android side to connect, and again every few seconds until it
    // has (it may not be ready when the app starts).
    tokio::spawn(async move {
        loop {
            if OUT.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
                #[cfg(target_os = "android")]
                {
                    let token = token.clone();
                    match tokio::task::spawn_blocking(move || crate::keystore::bridge_connect(port, &token)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => problem(Some(format!("Android side: {e:#}"))),
                        Err(e) => problem(Some(e.to_string())),
                    }
                }
                #[cfg(not(target_os = "android"))]
                {
                    let _ = (port, &token);
                    problem(Some("there is no Android side on this platform".into()));
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
}

async fn read_message(socket: &mut tokio::net::tcp::OwnedReadHalf) -> std::io::Result<(u8, Vec<u8>)> {
    let kind = socket.read_u8().await?;
    let length = socket.read_u32().await? as usize;
    if length > 8 << 20 {
        return Err(std::io::Error::other("message too large"));
    }
    let mut payload = vec![0u8; length];
    socket.read_exact(&mut payload).await?;
    Ok((kind, payload))
}

async fn serve(socket: tokio::net::TcpStream, expected: &str) -> anyhow::Result<()> {
    let _ = socket.set_nodelay(true);
    let (mut reader, mut writer) = socket.into_split();
    let (kind, hello) = read_message(&mut reader).await?;
    if kind != 0 || !super::store::same(&hello, expected.as_bytes()) {
        anyhow::bail!("refused a local connection without the token");
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    *OUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    CONNECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    problem(None);
    let writing = tokio::spawn(async move {
        while let Some(packet) = rx.recv().await {
            if writer.write_all(&packet).await.is_err() {
                break;
            }
            let _ = writer.flush().await;
            WRITTEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    });
    // A session may already be waiting for pictures.
    if super::session::any_active() {
        send(&json!({ "op": "start" }));
    }
    let result = async {
        loop {
            let (kind, payload) = read_message(&mut reader).await?;
            match kind {
                1 => {
                    let Ok(value) = serde_json::from_slice::<Value>(&payload) else { continue };
                    if value["t"] == "phone" {
                        *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(value.clone());
                    }
                    let _ = links().events.send(value);
                }
                2 if payload.len() > 9 => {
                    let pts_us = u64::from_be_bytes(payload[..8].try_into().unwrap_or_default());
                    let key = payload[8] != 0;
                    let data = bytes::Bytes::from(payload).slice(9..);
                    let _ = links().frames.send(Arc::new(Frame { pts_us, key, data }));
                }
                3 if payload.len() > 8 => {
                    let _ = links().sound.send(bytes::Bytes::from(payload).slice(8..));
                }
                _ => {}
            }
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    }
    .await;
    writing.abort();
    *OUT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    result
}
