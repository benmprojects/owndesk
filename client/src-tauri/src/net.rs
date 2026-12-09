//! HTTPS to a host, trusting exactly one certificate: the one whose SHA-256
//! fingerprint came from the pairing QR code. No certificate authority is
//! consulted, and any other certificate (an impostor on the network) fails the
//! handshake. The handshake's signatures are still verified, so the host must
//! hold the certificate's private key.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::store;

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
        let tcp = tokio::net::TcpStream::connect((address, port)).await?;
        tcp.set_nodelay(true)?;
        let connected = ms(started);
        let handshake = std::time::Instant::now();
        let mut tls = connector.connect(ServerName::try_from("owndesk.invalid")?.to_owned(), tcp).await?;
        let shook = ms(handshake);
        let asked = std::time::Instant::now();
        tls.write_all(format!("GET /api/hello HTTP/1.1\r\nhost: {address}\r\nconnection: close\r\n\r\n").as_bytes()).await?;
        let mut first = [0u8; 1];
        tls.read_exact(&mut first).await?;
        let replied = ms(asked);
        let mut rest = Vec::new();
        let _ = tls.read_to_end(&mut rest).await;
        anyhow::Ok((connected, shook, replied))
    };
    tokio::time::timeout(Duration::from_secs(5), exchange).await.map_err(|_| anyhow!("{address} did not answer"))?
}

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
    let connector = connector(fingerprint)?;
    let address = address.to_string();
    let exchange = async {
        let tcp = match tokio::time::timeout(Duration::from_secs(4), tokio::net::TcpStream::connect((address.as_str(), port))).await {
            Err(_) => bail!("did not answer"),
            // Android 17 refuses local-network connections until "Nearby devices" is allowed.
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                bail!("this device blocked the connection; allow \"Nearby devices\" for OwnDesk in Settings > Apps ({e})")
            }
            Ok(result) => result?,
        };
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
        let ended = tls.read_to_end(&mut raw).await.err();
        anyhow::Ok((raw, ended))
    };
    let (raw, ended) = tokio::time::timeout(limit, exchange).await.map_err(|_| anyhow!("the PC took too long to answer"))??;
    let (status, body) = parse_response(&raw)?;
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

    #[test]
    fn parses_replies() {
        let (status, body) = parse_response(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").unwrap();
        assert_eq!((status, body.as_slice()), (200, b"{}".as_slice()));
        let (status, body) = parse_response(b"HTTP/1.1 401 Unauthorized\r\ntransfer-encoding: chunked\r\n\r\n4\r\nsign\r\n0\r\n\r\n").unwrap();
        assert_eq!((status, body.as_slice()), (401, b"sign".as_slice()));
    }
}
