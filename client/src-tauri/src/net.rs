//! HTTPS to a host, trusting exactly one certificate: the one whose SHA-256
//! fingerprint came from the pairing QR code. No certificate authority is
//! consulted, and any other certificate (an impostor on the network) fails the
//! handshake. The handshake's signatures are still verified, so the host must
//! hold the certificate's private key.
//!
//! The connection is normally TCP to one of the host's addresses. When the
//! address is `RENDEZVOUS`, it is instead a tunnel through the host's
//! rendezvous server: the same pinned TLS runs inside it, so the server
//! carries only ciphertext and cannot stand in for the host.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::phonehost::rendezvous;
use crate::store;

/// The "address" that means: through the host's rendezvous server.
pub const RENDEZVOUS: &str = "rendezvous";

/// Servers learned from a pairing link, by host fingerprint, for the pairing
/// request itself (the host is not in the list yet).
static FROM_LINKS: std::sync::Mutex<Vec<(String, String, String)>> = std::sync::Mutex::new(Vec::new());

pub fn remember_server(fingerprint: &str, url: &str, key: &str) {
    let mut known = FROM_LINKS.lock().unwrap_or_else(|e| e.into_inner());
    known.retain(|(f, _, _)| f != fingerprint);
    known.push((fingerprint.to_string(), url.to_string(), key.to_string()));
}

/// The rendezvous server (address, key) for a host, if it has one.
pub fn server_for(fingerprint: &str) -> Option<(String, String)> {
    if let Some(saved) = store::find_host(fingerprint).ok().and_then(|h| h.rendezvous) {
        if let Ok(key) = saved.key() {
            return Some((saved.url, key));
        }
    }
    let known = FROM_LINKS.lock().unwrap_or_else(|e| e.into_inner());
    known.iter().find(|(f, _, _)| f == fingerprint).map(|(_, url, key)| (url.clone(), key.clone()))
}

trait Io: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Io for T {}

/// Opens the byte stream TLS will run over: TCP, or a rendezvous tunnel.
async fn open(address: &str, port: u16, fingerprint: &str) -> Result<Box<dyn Io>> {
    if address == RENDEZVOUS {
        let (url, key) = server_for(fingerprint).ok_or_else(|| anyhow!("no rendezvous server is known for it"))?;
        return Ok(Box::new(rendezvous::connect_to_host(&url, &key, fingerprint).await?));
    }
    let tcp = match tokio::time::timeout(Duration::from_secs(4), tokio::net::TcpStream::connect((address, port))).await {
        Err(_) => bail!("did not answer"),
        // Android 17 refuses local-network connections until "Nearby devices" is allowed.
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            bail!("this device blocked the connection; allow \"Nearby devices\" for OwnDesk in Settings > Apps ({e})")
        }
        Ok(result) => result?,
    };
    tcp.set_nodelay(true)?;
    Ok(Box::new(tcp))
}

#[derive(Debug)]
struct Pinned {
    fingerprint: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if store::b64(&store::sha256(end_entity.as_ref())) == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("this is not the PC you paired with (its certificate fingerprint differs)".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// A host's reply.
pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Result<serde_json::Value> {
        serde_json::from_slice(&self.body).map_err(|e| anyhow!("the PC sent an unexpected reply: {e}"))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).trim().to_string()
    }
}

/// One HTTPS request to `address:port`, pinned to `fingerprint`.
pub async fn request(
    address: &str,
    port: u16,
    fingerprint: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&serde_json::Value>,
    limit: Duration,
) -> Result<Reply> {
    let body = body.map(serde_json::to_vec).transpose()?.unwrap_or_default();
    let kind = (!body.is_empty()).then_some("application/json");
    request_raw(address, port, fingerprint, method, path, token, body, kind, limit).await
}

/// A TLS connector that trusts only the pinned certificate.
fn connector(fingerprint: &str) -> Result<tokio_rustls::TlsConnector> {
    #[allow(deprecated)] // ring has no post-quantum key exchange; fine for a pinned host
    let mut provider = rustls::crypto::ring::default_provider();
    // Offer ChaCha20-Poly1305 first. (The host follows the client's order.)
    provider.cipher_suites.sort_by_key(|suite| suite.suite() != rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
    let provider = Arc::new(provider);
    let config = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { fingerprint: fingerprint.to_string(), provider }))
        .with_no_client_auth();
    Ok(tokio_rustls::TlsConnector::from(Arc::new(config)))
}

/// Times one connection to the host, for the link check: how long to connect
/// (about one round trip), to finish the TLS handshake, and to get a reply to
/// `/api/hello`. Milliseconds.
pub async fn time_hello(address: &str, port: u16, fingerprint: &str) -> Result<(f64, f64, f64)> {
    let connector = connector(fingerprint)?;
    let ms = |since: std::time::Instant| since.elapsed().as_secs_f64() * 1000.0;
    let exchange = async {
        let started = std::time::Instant::now();
        let tcp = open(address, port, fingerprint).await?;
        let connected = ms(started);
        let handshake = std::time::Instant::now();
        let mut tls = connector.connect(ServerName::try_from("owndesk.invalid")?.to_owned(), tcp).await?;
        let shook = ms(handshake);
        let asked = std::time::Instant::now();
        tls.write_all(format!("GET /api/hello HTTP/1.1\r\nhost: {address}\r\nconnection: close\r\n\r\n").as_bytes()).await?;
        tls.flush().await?;
        let mut first = [0u8; 1];
        tls.read_exact(&mut first).await?;
        let replied = ms(asked);
        let mut rest = Vec::new();
        let _ = tls.read_to_end(&mut rest).await;
        anyhow::Ok((connected, shook, replied))
    };
    // A tunnel takes a few round trips to set up before the timing starts.
    let limit = Duration::from_secs(if address == RENDEZVOUS { 15 } else { 5 });
    tokio::time::timeout(limit, exchange).await.map_err(|_| anyhow!("{address} did not answer"))?
}

/// The most a host's reply may hold. The largest real ones are a piece of a
/// file (4 MiB) and a copied picture.
const MAX_REPLY: usize = 64 << 20;

/// One HTTPS request with a body of any kind (`content_type`, if any).
#[allow(clippy::too_many_arguments)]
pub async fn request_raw(
    address: &str,
    port: u16,
    fingerprint: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Vec<u8>,
    content_type: Option<&str>,
    limit: Duration,
) -> Result<Reply> {
    // These go into the request's first lines as they are, so nothing in them
    // may end a line or start a new one.
    let plain = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_graphic());
    if !method.bytes().all(|b| b.is_ascii_uppercase()) || !plain(method) || !plain(path) || !plain(address) {
        bail!("not a request this app makes");
    }
    if token.is_some_and(|t| !plain(t)) || content_type.is_some_and(|kind| !plain(kind)) {
        bail!("not a request this app makes");
    }
    let connector = connector(fingerprint)?;
    let address = address.to_string();
    let exchange = async {
        let tcp = open(&address, port, fingerprint).await?;
        let mut tls = connector.connect(ServerName::try_from("owndesk.invalid")?.to_owned(), tcp).await?;
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nhost: {address}\r\ncontent-length: {}\r\nconnection: close\r\n",
            body.len()
        );
        if let Some(kind) = content_type {
            head.push_str(&format!("content-type: {kind}\r\n"));
        }
        if let Some(token) = token {
            head.push_str(&format!("authorization: Bearer {token}\r\n"));
        }
        head.push_str("\r\n");
        tls.write_all(head.as_bytes()).await?;
        tls.write_all(&body).await?;
        // Without this the tail of a large request (up to 64 KB) can sit in
        // the TLS layer's buffer and never be sent, and the host waits for it.
        tls.flush().await?;
        let mut raw = Vec::new();
        // The host closes the connection after the reply. A TLS peer that
        // closes without close_notify is reported as an error after all the
        // data arrived, so keep what was read, and check below that it is all
        // there.
        // And no more than any reply should be: a host that keeps sending
        // must not be able to fill this device's memory.
        let ended = (&mut tls).take(MAX_REPLY as u64 + 1).read_to_end(&mut raw).await.err();
        if raw.len() > MAX_REPLY {
            bail!("the reply from the PC was too large");
        }
        anyhow::Ok((raw, ended))
    };
    let (raw, ended) = tokio::time::timeout(limit, exchange).await.map_err(|_| anyhow!("the PC took too long to answer"))??;
    // If the connection broke, say how: "no reply" alone hides the cause.
    let (status, body) = parse_response(&raw).map_err(|e| match &ended {
        Some(why) => anyhow!("{e} ({why}, after {} bytes)", raw.len()),
        None => e,
    })?;
    if let Some(expected) = content_length(&raw) {
        if body.len() < expected {
            let why = ended.map(|e| format!(" ({e})")).unwrap_or_default();
            bail!("the reply from the PC was cut short: {} of {expected} bytes{why}", body.len());
        }
    }
    Ok(Reply { status, body })
}

/// The content-length of a reply, if it gave one.
fn content_length(raw: &[u8]) -> Option<usize> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim().eq_ignore_ascii_case("content-length").then(|| value.trim().parse().ok()).flatten()
    })
}

fn parse_response(raw: &[u8]) -> Result<(u16, Vec<u8>)> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| anyhow!("no reply from the PC"))?;
    let head = std::str::from_utf8(&raw[..split])?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| anyhow!("bad reply from the PC"))?;
    let chunked = head.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.starts_with("transfer-encoding:") && line.contains("chunked")
    });
    let body = &raw[split + 4..];
    Ok((status, if chunked { dechunk(body)? } else { body.to_vec() }))
}

fn dechunk(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = data.windows(2).position(|w| w == b"\r\n").ok_or_else(|| anyhow!("bad chunk"))?;
        let size = usize::from_str_radix(std::str::from_utf8(&data[..line_end])?.split(';').next().unwrap_or("").trim(), 16)?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if data.len() < size {
            bail!("truncated reply");
        }
        out.extend_from_slice(&data[..size]);
        data = data[size..].strip_prefix(b"\r\n").unwrap_or(&data[size..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_request_that_could_smuggle_a_header_is_never_sent() {
        let ask = |method: &'static str, path: &'static str| request_raw("192.0.2.1", 1, "x", method, path, None, Vec::new(), None, Duration::from_millis(200));
        for (method, path) in [("GET", "/api/x\r\nx-evil: 1"), ("GET", "/api/x y"), ("GET\r\n", "/api/x"), ("get", "/api/x"), ("GET", "")] {
            let refused = ask(method, path).await.err().map(|e| e.to_string()).unwrap_or_default();
            assert_eq!(refused, "not a request this app makes", "{method:?} {path:?}");
        }
    }

    #[test]
    fn parses_replies() {
        let (status, body) = parse_response(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").unwrap();
        assert_eq!((status, body.as_slice()), (200, b"{}".as_slice()));
        let (status, body) = parse_response(b"HTTP/1.1 401 Unauthorized\r\ntransfer-encoding: chunked\r\n\r\n4\r\nsign\r\n0\r\n\r\n").unwrap();
        assert_eq!((status, body.as_slice()), (401, b"sign".as_slice()));
    }

    /// Pairs with, signs in to and queries a real host through a real
    /// rendezvous server, never touching the host's own addresses. Needs both
    /// running (see "Testing the rendezvous route" in client/README.md):
    ///
    ///   OWNDESK_TEST_LINK="https://…/#pair=…&fp=…&rv=…&rk=…" OWNDESK_CLIENT_DATA=<empty folder>
    ///   cargo test -- --ignored through_a_rendezvous_server
    #[tokio::test]
    #[ignore]
    async fn through_a_rendezvous_server() {
        let link = store::parse_link(&std::env::var("OWNDESK_TEST_LINK").expect("set OWNDESK_TEST_LINK")).unwrap();
        let (url, key) = link.rendezvous.clone().expect("the link has no rendezvous server (rv= and rk=)");
        let server = store::Rendezvous::new(&url, &key).unwrap();
        remember_server(&link.fingerprint, &server.url, &key);
        let ask = |method: &'static str, path: &'static str, token: Option<String>, body: Option<serde_json::Value>| {
            let fingerprint = link.fingerprint.clone();
            async move {
                request(RENDEZVOUS, 0, &fingerprint, method, path, token.as_deref(), body.as_ref(), Duration::from_secs(30)).await
            }
        };

        // The host answers, and it is the host the link named.
        let hello = ask("GET", "/api/hello", None, None).await.unwrap();
        assert_eq!(hello.status, 200);
        assert_eq!(hello.json().unwrap()["fingerprint"], link.fingerprint.as_str());

        // Any other certificate fails the handshake, tunnel or not.
        remember_server("someone-elses-fingerprint", &server.url, &key);
        let wrong = request(RENDEZVOUS, 0, "someone-elses-fingerprint", "GET", "/api/hello", None, None, Duration::from_secs(15)).await;
        assert!(wrong.is_err(), "a host that is not there must not answer");

        // A wrong server key gets nowhere near the host.
        remember_server(&link.fingerprint, &server.url, "not-the-key-0123456789");
        let refused = ask("GET", "/api/hello", None, None).await.err().expect("a wrong server key must be refused");
        assert!(format!("{refused:#}").contains("did not accept the server key"), "{refused:#}");
        remember_server(&link.fingerprint, &server.url, &key);

        // Pair, sign in and make a signed-in call, all through the tunnel.
        let identity = store::Identity::load().unwrap();
        let body = serde_json::json!({ "code": link.code, "name": "Rendezvous test", "public_key": store::b64(&identity.public_key()) });
        let paired = ask("POST", "/api/pair", None, Some(body)).await.unwrap();
        assert_eq!(paired.status, 200, "{}", paired.text());
        assert_eq!(paired.json().unwrap()["rendezvous"]["url"], server.url.as_str());

        let challenge = ask("GET", "/api/challenge", None, None).await.unwrap().json().unwrap();
        let nonce = challenge["nonce"].as_str().unwrap();
        let message = format!("owndesk-auth-v1\n{nonce}\n{}\n{}", link.fingerprint, identity.device_id());
        let body = serde_json::json!({ "device_id": identity.device_id(), "nonce": nonce, "signature": store::b64(&identity.sign(message.as_bytes())) });
        let signed_in = ask("POST", "/api/auth", None, Some(body)).await.unwrap();
        assert_eq!(signed_in.status, 200, "{}", signed_in.text());
        let token = signed_in.json().unwrap()["token"].as_str().unwrap().to_string();

        assert_eq!(ask("GET", "/api/windows", None, None).await.unwrap().status, 401);
        let windows = ask("GET", "/api/windows", Some(token.clone()), None).await.unwrap();
        assert_eq!(windows.status, 200);
        assert!(windows.json().unwrap().is_array());

        // Several at once, each on a tunnel of its own.
        let all = futures_util::future::join_all((0..6).map(|_| ask("GET", "/api/windows", Some(token.clone()), None))).await;
        assert!(all.iter().all(|reply| reply.as_ref().is_ok_and(|r| r.status == 200)));

        // The link check works through the tunnel too.
        let (connect, tls, reply) = time_hello(RENDEZVOUS, 0, &link.fingerprint).await.unwrap();
        println!("through the server: connect {connect:.0} ms, TLS {tls:.0} ms, reply {reply:.0} ms");
    }
}
