//! Reaching this host from anywhere, through a rendezvous server: a small
//! Cloudflare Worker the owner deploys to their own account (see the
//! `rendezvous` folder).
//!
//! The host keeps one WebSocket open to the server. When a paired device asks
//! the server for this host, the server says so on that socket, the host opens
//! a second WebSocket, and the server passes bytes between the two. Over those
//! bytes the device makes the very same pinned TLS connection it makes on the
//! local network, so the server (and anyone holding its key) sees only
//! ciphertext and can neither read nor impersonate anything: pairing, sign-in
//! and permissions work exactly as they do directly.
//!
//! The video itself does not go through the Worker. It goes peer to peer where
//! the networks allow (found with STUN), or through the TURN relay the server
//! hands out addresses for; either way it is encrypted end to end by WebRTC.
//!
//! Settings live in `rendezvous.json` in the data folder, the key sealed like
//! the host key. The phone app shares this file (as `phonehost::rendezvous`),
//! and the apps use `connect` and `WsIo` for their end of a tunnel.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::future::Future;
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use super::store;

pub type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Free and needs no account; used when the server can't be asked.
const STUN: &str = "stun:stun.cloudflare.com:3478";

// ── settings ────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// `https://name.workers.dev` (no path).
    pub url: String,
    /// The server key every host and device presents.
    pub key: String,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    url: String,
    /// The key, sealed like the host key, base64url.
    key: String,
}

fn path() -> PathBuf {
    store::data_dir().join("rendezvous.json")
}

/// A server address as people type it, made uniform: `https://host`.
/// Plain http is accepted only for a server on this machine (testing).
pub fn tidy_url(url: &str) -> Result<String> {
    let url = url.trim().trim_end_matches('/');
    let url = if url.contains("://") { url.to_string() } else { format!("https://{url}") };
    let (scheme, rest) = url.split_once("://").unwrap_or(("", ""));
    // The name itself, not anything that merely starts with it
    // (`127.0.0.1.example.com` is somebody else's server).
    let local = matches!(rest.split(':').next(), Some("127.0.0.1" | "localhost"));
    if scheme != "https" && !(scheme == "http" && local) {
        bail!("the rendezvous address must start with https://");
    }
    let plain = rest.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
    if rest.is_empty() || !plain {
        bail!("give just the server's address, like https://owndesk-rendezvous.example.workers.dev");
    }
    Ok(format!("{scheme}://{}", rest.to_ascii_lowercase()))
}

/// Keys go in pairing links, so they are kept to letters, digits, `-` and `_`.
pub fn tidy_key(key: &str) -> Result<String> {
    let key = key.trim();
    let plain = key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if !(16..=128).contains(&key.len()) || !plain {
        bail!("the server key must be 16 to 128 letters, digits, - or _");
    }
    Ok(key.to_string())
}

pub fn load() -> Option<Settings> {
    let saved: Saved = serde_json::from_slice(&std::fs::read(path()).ok()?).ok()?;
    let key = String::from_utf8(store::unprotect(&store::unb64(&saved.key).ok()?).ok()?).ok()?;
    Some(Settings { url: saved.url, key })
}

pub fn save(url: &str, key: &str) -> Result<Settings> {
    let settings = Settings { url: tidy_url(url)?, key: tidy_key(key)? };
    let saved = Saved { url: settings.url.clone(), key: store::b64(&store::protect(settings.key.as_bytes())?) };
    store::write_atomic(&path(), &serde_json::to_vec_pretty(&saved)?)?;
    Ok(settings)
}

pub fn clear() -> Result<()> {
    match std::fs::remove_file(path()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).context("could not remove rendezvous.json"),
        _ => Ok(()),
    }
}

/// What a pairing link adds so the new device can use the server too.
pub fn link_part() -> String {
    match load() {
        Some(s) => format!("&rv={}&rk={}", s.url.strip_prefix("https://").unwrap_or(&s.url), s.key),
        None => String::new(),
    }
}

/// The same, for a device that is already paired (in the sign-in reply).
pub fn for_devices() -> serde_json::Value {
    match load() {
        Some(s) => serde_json::json!({ "url": s.url, "key": s.key }),
        None => serde_json::Value::Null,
    }
}

// ── status ──────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail", rename_all = "lowercase")]
pub enum Status {
    /// No server is set.
    Off,
    Connecting,
    Connected,
    Problem(String),
}

static STATUS: Mutex<Status> = Mutex::new(Status::Off);

#[allow(dead_code)] // the phone app's "This phone" page shows it
pub fn status() -> Status {
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn status_path() -> PathBuf {
    store::data_dir().join("rendezvous.status")
}

fn set_status(status: Status) {
    let mut current = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    if *current != status {
        // Also on disk, for `owndesk rendezvous` in another process.
        let _ = store::write_atomic(&status_path(), serde_json::json!({ "status": status, "time": store::now_secs() }).to_string().as_bytes());
        *current = status;
    }
}

/// The status the serving process last wrote, and when (Unix seconds).
pub fn saved_status() -> Option<(Status, u64)> {
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(status_path()).ok()?).ok()?;
    Some((serde_json::from_value(value["status"].clone()).ok()?, value["time"].as_u64()?))
}

// ── the standing connection ─────────────────────────────────────────────────

/// One end of a tunnel, and the address the server says the device has (used
/// for the log and for lockouts, as a direct connection's address is).
pub type Serve = Arc<dyn Fn(WsIo, IpAddr) + Send + Sync>;

/// Stays connected to the rendezvous server for as long as one is set,
/// handing each incoming tunnel to `serve`. Never returns.
pub async fn run(fingerprint: String, serve: Serve) {
    let mut wait = 2u64;
    loop {
        let Some(settings) = load() else {
            set_status(Status::Off);
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        set_status(Status::Connecting);
        let started = Instant::now();
        let outcome = control(&settings, &fingerprint, &serve).await;
        *ICE_ASK.lock().unwrap_or_else(|e| e.into_inner()) = None;
        match outcome {
            // The settings changed: start again with the new ones at once.
            Ok(()) => wait = 2,
            Err(e) => {
                set_status(Status::Problem(format!("{e:#}")));
                if started.elapsed() > Duration::from_secs(60) {
                    wait = 2;
                }
                // Another copy of this host took over: don't fight it.
                let pause = if e.is::<Replaced>() { 60 } else { wait };
                tokio::time::sleep(Duration::from_secs(pause)).await;
                wait = (wait * 2).min(60);
            }
        }
    }
}

#[derive(Debug)]
struct Replaced;

impl std::fmt::Display for Replaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another copy of this host connected to the rendezvous server")
    }
}

impl std::error::Error for Replaced {}

async fn control(settings: &Settings, fingerprint: &str, serve: &Serve) -> Result<()> {
    let path = format!("/v1/host/{fingerprint}");
    let attempt = connect(&settings.url, &path, &settings.key);
    let mut ws = tokio::time::timeout(Duration::from_secs(15), attempt).await.map_err(|_| anyhow!("the rendezvous server did not answer"))??;
    set_status(Status::Connected);

    let (ask_tx, mut ask_rx) = mpsc::channel::<oneshot::Sender<Vec<IceServer>>>(8);
    *ICE_ASK.lock().unwrap_or_else(|e| e.into_inner()) = Some(ask_tx);
    let mut asked: HashMap<u64, oneshot::Sender<Vec<IceServer>>> = HashMap::new();
    let mut next = 0u64;

    let mut ping = tokio::time::interval(Duration::from_secs(25));
    let mut check = tokio::time::interval(Duration::from_secs(5));
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            message = ws.next() => {
                let text = match message {
                    None => bail!("the rendezvous server closed the connection"),
                    Some(Err(e)) => bail!("lost the rendezvous server: {e}"),
                    Some(Ok(Message::Close(frame))) => {
                        if frame.as_ref().is_some_and(|f| u16::from(f.code) == 4000) {
                            return Err(Replaced.into());
                        }
                        bail!("the rendezvous server closed the connection");
                    }
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(_)) => continue,
                };
                heard = Instant::now();
                if text.as_str() == "pong" {
                    continue;
                }
                let Ok(said) = serde_json::from_str::<serde_json::Value>(text.as_str()) else { continue };
                match said["t"].as_str() {
                    Some("open") => {
                        let id = said["id"].as_str().unwrap_or_default().to_string();
                        if id.len() != 32 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
                            continue;
                        }
                        let ip = said["ip"].as_str().and_then(|ip| ip.parse().ok()).unwrap_or(IpAddr::from([0, 0, 0, 0]));
                        tokio::spawn(tunnel(settings.clone(), fingerprint.to_string(), id, ip, Arc::clone(serve)));
                    }
                    Some("ice") => {
                        if let Some(reply) = said["n"].as_u64().and_then(|n| asked.remove(&n)) {
                            let servers: Vec<IceServer> = serde_json::from_value(said["iceServers"].clone()).unwrap_or_default();
                            let _ = reply.send(servers);
                        }
                    }
                    _ => {}
                }
            }
            _ = ping.tick() => {
                if heard.elapsed() > Duration::from_secs(70) {
                    bail!("the rendezvous server stopped answering");
                }
                ws.send(Message::Text("ping".into())).await.map_err(|e| anyhow!("lost the rendezvous server: {e}"))?;
            }
            _ = check.tick() => {
                if load().as_ref() != Some(settings) {
                    let _ = ws.close(None).await;
                    return Ok(());
                }
            }
            Some(reply) = ask_rx.recv() => {
                next += 1;
                asked.retain(|_, waiting| !waiting.is_closed());
                asked.insert(next, reply);
                let ask = serde_json::json!({ "t": "ice", "n": next }).to_string();
                ws.send(Message::Text(ask.into())).await.map_err(|e| anyhow!("lost the rendezvous server: {e}"))?;
            }
        }
    }
}

/// Opens this host's end of a tunnel and hands it over to be served.
async fn tunnel(settings: Settings, fingerprint: String, id: String, ip: IpAddr, serve: Serve) {
    let path = format!("/v1/host/{fingerprint}/tunnel/{id}");
    let attempt = connect(&settings.url, &path, &settings.key);
    if let Ok(Ok(ws)) = tokio::time::timeout(Duration::from_secs(10), attempt).await {
        serve(WsIo::new(ws), ip);
    }
}

// ── STUN and TURN addresses ─────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub credential: String,
}

static ICE_ASK: Mutex<Option<mpsc::Sender<oneshot::Sender<Vec<IceServer>>>>> = Mutex::new(None);
static ICE: Mutex<Option<(Instant, Vec<IceServer>)>> = Mutex::new(None);

/// The STUN and TURN servers for a session that came through the rendezvous
/// server, asked for on the standing connection (and kept for ten minutes).
/// Only UDP addresses: that is what the host's WebRTC stack is used with.
pub async fn ice_servers() -> Vec<IceServer> {
    let fallback = || vec![IceServer { urls: vec![STUN.to_string()], ..Default::default() }];
    if let Some((when, servers)) = ICE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if when.elapsed() < Duration::from_secs(600) {
            return servers.clone();
        }
    }
    let Some(ask) = ICE_ASK.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return fallback() };
    let (reply_tx, reply_rx) = oneshot::channel();
    if ask.send(reply_tx).await.is_err() {
        return fallback();
    }
    let Ok(Ok(servers)) = tokio::time::timeout(Duration::from_secs(4), reply_rx).await else { return fallback() };
    let servers = udp_only(servers);
    if servers.is_empty() {
        return fallback();
    }
    *ICE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), servers.clone()));
    servers
}

fn udp_only(servers: Vec<IceServer>) -> Vec<IceServer> {
    servers
        .into_iter()
        .filter_map(|mut server| {
            server.urls.retain(|url| url.starts_with("stun:") || (url.starts_with("turn:") && url.contains("transport=udp")));
            (!server.urls.is_empty()).then_some(server)
        })
        .collect()
}

// ── WebSockets ──────────────────────────────────────────────────────────────

/// TLS to the rendezvous server itself, checked against the usual public
/// certificate authorities (it is an ordinary website). What travels inside
/// a tunnel is protected separately, by the pinned host certificate.
fn public_tls() -> Result<Arc<rustls::ClientConfig>> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(Arc::clone(config));
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::clone(CONFIG.get_or_init(|| Arc::new(config))))
}

/// Opens a WebSocket to `path` on the rendezvous server at `url`.
pub async fn connect(url: &str, path: &str, key: &str) -> Result<Socket> {
    use tungstenite::client::IntoClientRequest;
    let (scheme, rest) = url.split_once("://").ok_or_else(|| anyhow!("bad rendezvous address"))?;
    let plain = scheme == "http";
    let mut request = format!("{}://{rest}{path}", if plain { "ws" } else { "wss" }).into_client_request()?;
    request.headers_mut().insert("authorization", format!("Bearer {key}").parse()?);
    let connector = if plain { Connector::Plain } else { Connector::Rustls(public_tls()?) };
    match tokio_tungstenite::connect_async_tls_with_config(request, None, true, Some(connector)).await {
        Ok((socket, _)) => Ok(socket),
        Err(tungstenite::Error::Http(response)) => match response.status().as_u16() {
            401 => bail!("the rendezvous server did not accept the server key"),
            503 if path.starts_with("/v1/connect/") => bail!("it is not connected to the rendezvous server"),
            status => {
                let said = response.body().as_ref().map(|b| String::from_utf8_lossy(b).trim().to_string()).filter(|s| !s.is_empty());
                bail!("the rendezvous server said: {}", said.unwrap_or_else(|| status.to_string()))
            }
        },
        Err(e) => bail!("could not reach the rendezvous server: {e}"),
    }
}

/// A device's end: asks the server for `fingerprint`'s host and waits until
/// the host has joined.
#[allow(dead_code)] // used by the apps, which share this file
pub async fn connect_to_host(url: &str, key: &str, fingerprint: &str) -> Result<WsIo> {
    let mut socket = connect(url, &format!("/v1/connect/{fingerprint}"), key).await?;
    let joined = async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) if text.as_str() == "ready" => return Ok(()),
                Some(Ok(Message::Close(_))) | None => bail!("the rendezvous server closed the connection"),
                Some(Err(e)) => bail!("lost the rendezvous server: {e}"),
                Some(Ok(_)) => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), joined).await.map_err(|_| anyhow!("it did not pick up through the rendezvous server"))??;
    Ok(WsIo::new(socket))
}

/// A WebSocket as a plain byte stream (binary messages, in order), so TLS and
/// HTTP run over a tunnel exactly as they do over TCP.
pub struct WsIo {
    socket: Socket,
    /// What is left of the message being read.
    rest: bytes::Bytes,
    ended: bool,
    /// Set once our Close has been sent: how long to wait for the other
    /// side's (see `poll_shutdown`).
    closing: Option<Pin<Box<tokio::time::Sleep>>>,
}

/// How long to wait for the server to acknowledge a close.
const CLOSE_WAIT: Duration = Duration::from_secs(3);

impl WsIo {
    pub fn new(socket: Socket) -> WsIo {
        WsIo { socket, rest: bytes::Bytes::new(), ended: false, closing: None }
    }
}

fn io_error(e: tungstenite::Error) -> std::io::Error {
    std::io::Error::other(e)
}

impl AsyncRead for WsIo {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        loop {
            if !self.rest.is_empty() {
                let n = buf.remaining().min(self.rest.len());
                buf.put_slice(&self.rest.split_to(n));
                return Poll::Ready(Ok(()));
            }
            if self.ended {
                return Poll::Ready(Ok(()));
            }
            match ready!(Pin::new(&mut self.socket).poll_next(cx)) {
                Some(Ok(Message::Binary(data))) => self.rest = data,
                Some(Ok(Message::Close(_))) | None => self.ended = true,
                Some(Ok(_)) => {}
                // The other end going away is the end of the stream.
                Some(Err(
                    tungstenite::Error::ConnectionClosed
                    | tungstenite::Error::AlreadyClosed
                    | tungstenite::Error::Protocol(tungstenite::error::ProtocolError::ResetWithoutClosingHandshake),
                )) => self.ended = true,
                Some(Err(e)) => return Poll::Ready(Err(io_error(e))),
            }
        }
    }
}

impl AsyncWrite for WsIo {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        ready!(Pin::new(&mut self.socket).poll_ready(cx)).map_err(io_error)?;
        // Small messages: the server passes each one on whole.
        let n = buf.len().min(32 * 1024);
        Pin::new(&mut self.socket).start_send(Message::Binary(bytes::Bytes::copy_from_slice(&buf[..n]))).map_err(io_error)?;
        // Send it now rather than when the caller next flushes: a caller that
        // writes and then waits for the reply would otherwise wait for ever.
        let _ = Pin::new(&mut self.socket).poll_flush(cx);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx).map_err(io_error)
    }

    /// Closes the WebSocket properly: sends Close, then waits (briefly) for
    /// the server's Close in return. Dropping the connection straight after
    /// the last write instead lets the close overtake that write on the way
    /// through the server, and the other end then sees the tunnel end with
    /// the reply missing.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.closing.is_none() {
            match ready!(Pin::new(&mut self.socket).poll_close(cx)) {
                Ok(()) | Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {}
                Err(e) => return Poll::Ready(Err(io_error(e))),
            }
            self.closing = Some(Box::pin(tokio::time::sleep(CLOSE_WAIT)));
        }
        loop {
            if self.ended {
                return Poll::Ready(Ok(()));
            }
            match Pin::new(&mut self.socket).poll_next(cx) {
                // Anything that still arrives is not wanted any more.
                Poll::Ready(Some(Ok(Message::Close(_)))) | Poll::Ready(None) | Poll::Ready(Some(Err(_))) => self.ended = true,
                Poll::Ready(Some(Ok(_))) => {}
                Poll::Pending => {
                    let waited = self.closing.as_mut().is_some_and(|wait| wait.as_mut().poll(cx).is_ready());
                    return if waited { Poll::Ready(Ok(())) } else { Poll::Pending };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_made_uniform() {
        assert_eq!(tidy_url("OwnDesk-RV.example.workers.dev/").unwrap(), "https://owndesk-rv.example.workers.dev");
        assert_eq!(tidy_url(" https://rv.example.com ").unwrap(), "https://rv.example.com");
        assert_eq!(tidy_url("http://127.0.0.1:18787").unwrap(), "http://127.0.0.1:18787");
        // Never plain http to anywhere else, and no paths, logins or queries.
        assert!(tidy_url("http://rv.example.com").is_err());
        assert!(tidy_url("http://127.0.0.1.example.com").is_err());
        assert!(tidy_url("http://localhost.example.com:8080").is_err());
        assert_eq!(tidy_url("http://localhost:18787").unwrap(), "http://localhost:18787");
        assert!(tidy_url("https://rv.example.com/path").is_err());
        assert!(tidy_url("https://user@rv.example.com").is_err());
        assert!(tidy_url("ftp://rv.example.com").is_err());
        assert!(tidy_url("").is_err());
    }

    #[test]
    fn keys_must_be_long_and_link_safe() {
        assert!(tidy_key("0123456789abcdef").is_ok());
        assert!(tidy_key("short").is_err());
        assert!(tidy_key("0123456789abcde&rk=x").is_err());
        assert!(tidy_key(&"k".repeat(129)).is_err());
    }

    #[test]
    fn hosts_use_only_udp_addresses() {
        let servers = vec![
            IceServer { urls: vec!["stun:stun.cloudflare.com:3478".into(), "stun:stun.cloudflare.com:443".into()], ..Default::default() },
            IceServer {
                urls: vec![
                    "turn:turn.cloudflare.com:3478?transport=udp".into(),
                    "turn:turn.cloudflare.com:3478?transport=tcp".into(),
                    "turns:turn.cloudflare.com:5349?transport=tcp".into(),
                ],
                username: "u".into(),
                credential: "c".into(),
            },
            IceServer { urls: vec!["turns:turn.cloudflare.com:443?transport=tcp".into()], ..Default::default() },
        ];
        let kept = udp_only(servers);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].urls.len(), 2);
        assert_eq!(kept[1].urls, vec!["turn:turn.cloudflare.com:3478?transport=udp".to_string()]);
        assert_eq!(kept[1].username, "u");
    }
}
