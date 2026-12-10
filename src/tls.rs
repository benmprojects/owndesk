//! HTTPS for the viewer API: a self-signed certificate made on first run,
//! whose SHA-256 fingerprint is the host's identity. Clients learn the
//! fingerprint from the pairing QR code and pin it, so no certificate
//! authority is involved.
//!
//! Connections are accepted only from local-network and Tailscale addresses.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::ConnectInfo;
use hyper_util::rt::TokioIo;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use super::store;

pub struct HostIdentity {
    pub cert: Vec<u8>,
    key: Vec<u8>,
    /// SHA-256 of the certificate (DER), base64url.
    pub fingerprint: String,
}

impl HostIdentity {
    /// The fingerprint in the colon-separated hex form people compare by eye.
    pub fn fingerprint_hex(&self) -> String {
        store::sha256(&self.cert).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
    }
}

/// Loads the host certificate and key, creating them on first run.
pub fn identity() -> Result<HostIdentity> {
    let dir = store::data_dir();
    let cert_path = dir.join("host.cer");
    let key_path = dir.join("host.key");
    if let (Ok(cert), Ok(sealed)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
        let key = store::unprotect(&sealed).context("could not unlock the host key (host.key)")?;
        let fingerprint = store::b64(&store::sha256(&cert));
        return Ok(HostIdentity { cert, key, fingerprint });
    }
    let name = store::host_name();
    // A DNS-safe version of the name for the certificate (the phone's name
    // may have spaces); clients pin the fingerprint, not the name.
    let dns: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    let mut params = rcgen::CertificateParams::new(vec![dns, "localhost".into()])?;
    params.distinguished_name.push(rcgen::DnType::CommonName, format!("OwnDesk {name}"));
    let key_pair = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key_pair)?;
    let cert = cert.der().to_vec();
    let key = key_pair.serialize_der();
    store::write_atomic(&key_path, &store::protect(&key)?)?;
    store::write_atomic(&cert_path, &cert)?;
    let fingerprint = store::b64(&store::sha256(&cert));
    Ok(HostIdentity { cert, key, fingerprint })
}

/// The fingerprint alone (for the pairing command, which never needs the key).
/// Creates the identity if there is none yet.
pub fn fingerprint() -> Result<String> {
    match std::fs::read(store::data_dir().join("host.cer")) {
        Ok(cert) => Ok(store::b64(&store::sha256(&cert))),
        Err(_) => Ok(identity()?.fingerprint),
    }
}

/// Addresses allowed to connect: loopback, private LAN ranges, link-local and
/// Tailscale (100.64.0.0/10 and its fd7a:115c:a1e0::/48 IPv6 range), the same
/// as the firewall rule. Anything else is dropped before TLS starts.
pub fn allowed_peer(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => {
            let [first, second, third, ..] = v6.segments();
            v6.is_loopback() || [first, second, third] == [0xfd7a, 0x115c, 0xa1e0] || (first & 0xffc0) == 0xfe80
        }
    }
}

/// How a request reached the host: directly (local network or Tailscale), or
/// through the rendezvous server. Every request carries one of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Direct,
    Rendezvous,
}

impl Route {
    /// For log lines: "" or " through the rendezvous server".
    pub fn note(self) -> &'static str {
        match self {
            Route::Direct => "",
            Route::Rendezvous => " through the rendezvous server",
        }
    }
}

/// Serves `app` over HTTPS on `listener` until the process ends. If a
/// rendezvous server is set up, connections arriving through it are served
/// the same way: same certificate, same sign-in, same permissions.
pub async fn serve(listener: tokio::net::TcpListener, identity: &HostIdentity, app: Router) -> Result<()> {
    // ring has no post-quantum key exchange; fine for a pinned self-signed host.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(identity.cert.clone())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key.clone())),
        )?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

    let through_server = {
        let (acceptor, app) = (acceptor.clone(), app.clone());
        super::rendezvous::run(
            identity.fingerprint.clone(),
            Arc::new(move |tunnel, ip| {
                tokio::spawn(connection(acceptor.clone(), app.clone(), tunnel, SocketAddr::new(ip, 0), Route::Rendezvous));
            }),
        )
    };
    let direct = async {
        loop {
            let (tcp, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    eprintln!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            if !allowed_peer(peer.ip()) {
                super::audit::record(super::audit::Event::Refused, &format!("connection from {} dropped: not a local or Tailscale address", peer.ip()));
                continue;
            }
            tokio::spawn(connection(acceptor.clone(), app.clone(), tcp, peer, Route::Direct));
        }
    };
    // Both run inside this future, so stopping it (the phone host being
    // turned off) also drops the connection to the rendezvous server.
    tokio::join!(through_server, direct);
    Ok(())
}

/// One connection: the TLS handshake, then HTTP.
async fn connection<S>(acceptor: tokio_rustls::TlsAcceptor, app: Router, stream: S, peer: SocketAddr, route: Route)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let Ok(Ok(tls)) = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await else {
        return;
    };
    let service = hyper::service::service_fn(move |mut request: hyper::Request<hyper::body::Incoming>| {
        request.extensions_mut().insert(ConnectInfo::<SocketAddr>(peer));
        request.extensions_mut().insert(route);
        tower::ServiceExt::oneshot(app.clone(), request)
    });
    let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(tls), service).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_and_tailscale_peers_are_allowed() {
        let ok = |s: &str| allowed_peer(s.parse().unwrap());
        assert!(ok("127.0.0.1"));
        assert!(ok("192.168.1.10"));
        assert!(ok("10.1.2.3"));
        assert!(ok("172.20.0.1"));
        assert!(ok("100.100.10.30")); // Tailscale
        assert!(ok("169.254.1.1"));
        assert!(ok("::1"));
        assert!(ok("fd7a:115c:a1e0::1")); // Tailscale IPv6
        assert!(ok("fe80::1"));
        assert!(ok("::ffff:192.168.1.5"));
        assert!(!ok("8.8.8.8"));
        assert!(!ok("100.128.0.1")); // just outside 100.64/10
        assert!(!ok("172.32.0.1"));
        assert!(!ok("2001:4860::8888"));
        assert!(!ok("fd00::1")); // some other private IPv6 network, which the firewall rule does not admit either
        assert!(!ok("fd7a:115c:a1e1::1"));
        assert!(!ok("::ffff:8.8.8.8"));
    }
}
