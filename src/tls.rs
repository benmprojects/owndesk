//! HTTPS for the viewer API: a self-signed certificate made on first run,
//! whose SHA-256 fingerprint is the host's identity. Clients learn the
//! fingerprint from the pairing QR code and pin it, so no certificate
//! authority is involved.
//!
//! Connections are accepted only from local-network and Tailscale addresses.
//!
//! A Windows host can also hold a second certificate, one browsers trust, for
//! its Tailscale name (see `tailcert.rs`). Which one a connection gets depends
//! on the name it asks for (SNI): the Tailscale name gets that certificate;
//! anything else (the app asks for `owndesk.invalid`, and a browser that opens
//! an IP address asks for none) gets the self-signed one, so pinning is
//! unchanged.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::ConnectInfo;
use hyper_util::rt::TokioIo;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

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

// ── which certificate a connection gets ─────────────────────────────────────

/// A certificate for one DNS name that browsers trust (the Tailscale one).
pub type Named = (String, Arc<CertifiedKey>);

/// The certificate this host serves besides its own, if any. Changed while
/// the host runs (`set_named`); a phone host never sets it.
static NAMED: RwLock<Option<Named>> = RwLock::new(None);

/// From now on, serves `cert` to connections that ask for its name. `None`
/// goes back to the self-signed certificate for everyone.
pub fn set_named(cert: Option<Named>) {
    *NAMED.write().unwrap_or_else(|e| e.into_inner()) = cert;
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    // ring has no post-quantum key exchange; fine for a pinned self-signed host.
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

/// A certificate chain and its key, ready to serve. Fails if the key does
/// not belong to the first certificate.
pub fn certified_key(chain: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>) -> Result<Arc<CertifiedKey>> {
    Ok(Arc::new(CertifiedKey::from_der(chain, key, &provider())?))
}

fn server_config(own: Arc<CertifiedKey>, named: &'static RwLock<Option<Named>>) -> Result<rustls::ServerConfig> {
    let mut config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(ByName { own, named }));
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// Picks the certificate by the name the client asked for.
struct ByName {
    own: Arc<CertifiedKey>,
    named: &'static RwLock<Option<Named>>,
}

impl std::fmt::Debug for ByName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ByName")
    }
}

impl ResolvesServerCert for ByName {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let named = self.named.read().unwrap_or_else(|e| e.into_inner());
        Some(choose(hello.server_name(), &self.own, named.as_ref()))
    }
}

/// The named certificate if the client asked for exactly its name (DNS names
/// ignore case and a final dot); the host's own certificate for any other
/// name, and when the client asked for none.
fn choose(asked: Option<&str>, own: &Arc<CertifiedKey>, named: Option<&Named>) -> Arc<CertifiedKey> {
    let plain = |name: &str| name.trim_end_matches('.').to_ascii_lowercase();
    match (asked, named) {
        (Some(asked), Some((name, cert))) if !asked.is_empty() && plain(asked) == plain(name) => Arc::clone(cert),
        _ => Arc::clone(own),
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
    let own = certified_key(
        vec![CertificateDer::from(identity.cert.clone())],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key.clone())),
    )?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config(own, &NAMED)?));
    // Held for as long as this serves. When it goes, so does every connection.
    let (serving, on) = tokio::sync::watch::channel(());

    let through_server = {
        let (acceptor, app, on) = (acceptor.clone(), app.clone(), on.clone());
        super::rendezvous::run(
            identity.fingerprint.clone(),
            Arc::new(move |tunnel, ip| {
                spawn_while(&on, connection(acceptor.clone(), app.clone(), tunnel, SocketAddr::new(ip, 0), Route::Rendezvous));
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
            spawn_while(&on, connection(acceptor.clone(), app.clone(), tcp, peer, Route::Direct));
        }
    };
    // Both run inside this future, so stopping it (the phone host being
    // turned off) also drops the connection to the rendezvous server.
    tokio::join!(through_server, direct);
    drop(serving);
    Ok(())
}

/// Runs `work` until it is done or the sender of `on` has gone, whichever is
/// first. A connection that outlived the server would still be answered after
/// the host was turned off.
fn spawn_while(on: &tokio::sync::watch::Receiver<()>, work: impl Future<Output = ()> + Send + 'static) {
    let mut on = on.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = work => {}
            // Nothing is ever sent, so this answers only when the sender goes.
            _ = on.changed() => {}
        }
    });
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

    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, SignatureScheme};
    use std::sync::Mutex;

    /// A self-signed certificate for `name`: its DER, and ready to serve.
    fn made(name: &str) -> (Vec<u8>, Arc<CertifiedKey>) {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap().self_signed(&key).unwrap().der().to_vec();
        let ready = certified_key(vec![CertificateDer::from(cert.clone())], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()))).unwrap();
        (cert, ready)
    }

    #[tokio::test]
    async fn connections_end_with_the_server() {
        let (serving, on) = tokio::sync::watch::channel(());
        let (open, mut closed) = tokio::sync::mpsc::channel::<()>(1);
        spawn_while(&on, async move {
            let _open = open;
            std::future::pending::<()>().await;
        });
        // Still there while the server runs...
        let wait = Duration::from_millis(100);
        assert!(tokio::time::timeout(wait, closed.recv()).await.is_err());
        // ...and dropped with it, whatever it was in the middle of.
        drop(serving);
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), closed.recv()).await, Ok(None));
    }

    #[test]
    fn the_named_certificate_goes_only_to_its_own_name() {
        let (_, own) = made("own");
        let (_, tail) = made("pc.example.ts.net");
        let named = ("pc.example.ts.net".to_string(), Arc::clone(&tail));
        let gets = |asked: Option<&str>, named: Option<&Named>| choose(asked, &own, named);
        assert!(Arc::ptr_eq(&gets(Some("pc.example.ts.net"), Some(&named)), &tail));
        assert!(Arc::ptr_eq(&gets(Some("PC.Example.TS.NET"), Some(&named)), &tail));
        assert!(Arc::ptr_eq(&gets(Some("pc.example.ts.net."), Some(&named)), &tail));
        // The app's name, no name (an IP address), other names: the pinned one.
        assert!(Arc::ptr_eq(&gets(Some("owndesk.invalid"), Some(&named)), &own));
        assert!(Arc::ptr_eq(&gets(None, Some(&named)), &own));
        assert!(Arc::ptr_eq(&gets(Some(""), Some(&named)), &own));
        assert!(Arc::ptr_eq(&gets(Some("other.example.ts.net"), Some(&named)), &own));
        assert!(Arc::ptr_eq(&gets(Some("pc.example.ts.net.evil"), Some(&named)), &own));
        // Turned off: everyone gets the host's own certificate.
        assert!(Arc::ptr_eq(&gets(Some("pc.example.ts.net"), None), &own));
    }

    /// Accepts any certificate and keeps the one the server showed.
    #[derive(Debug)]
    struct Shown(Mutex<Vec<u8>>, Arc<rustls::crypto::CryptoProvider>);

    impl ServerCertVerifier for Shown {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            *self.0.lock().unwrap() = end_entity.to_vec();
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(message, cert, dss, &self.1.signature_verification_algorithms)
        }
        fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(message, cert, dss, &self.1.signature_verification_algorithms)
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.1.signature_verification_algorithms.supported_schemes()
        }
    }

    /// A full handshake in memory: which certificate does a client asking
    /// for `asked` get?
    fn handshake(server: &Arc<rustls::ServerConfig>, asked: ServerName<'static>) -> Vec<u8> {
        let verifier = Arc::new(Shown(Mutex::new(Vec::new()), provider()));
        let config = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone())
            .with_no_client_auth();
        let mut client = rustls::ClientConnection::new(Arc::new(config), asked).unwrap();
        let mut server = rustls::ServerConnection::new(Arc::clone(server)).unwrap();
        for _ in 0..20 {
            if !client.is_handshaking() && !server.is_handshaking() {
                break;
            }
            let mut wire = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut wire).unwrap();
            }
            let mut from_client = &wire[..];
            while !from_client.is_empty() {
                server.read_tls(&mut from_client).unwrap();
                server.process_new_packets().unwrap();
            }
            let mut wire = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut wire).unwrap();
            }
            let mut from_server = &wire[..];
            while !from_server.is_empty() {
                client.read_tls(&mut from_server).unwrap();
                client.process_new_packets().unwrap();
            }
        }
        assert!(!client.is_handshaking(), "the handshake did not finish");
        verifier.0.lock().unwrap().clone()
    }

    #[test]
    fn a_real_handshake_gets_the_certificate_for_the_name_it_asks_for() {
        let (own_der, own) = made("own");
        let (tail_der, tail) = made("pc.example.ts.net");
        let named: &'static RwLock<Option<Named>> = Box::leak(Box::new(RwLock::new(Some(("pc.example.ts.net".into(), tail)))));
        let server = Arc::new(server_config(own, named).unwrap());
        let dns = |name: &str| ServerName::try_from(name.to_string()).unwrap();
        // A browser opening the Tailscale name.
        assert_eq!(handshake(&server, dns("pc.example.ts.net")), tail_der);
        // The app (it always asks for this name, and pins the fingerprint).
        assert_eq!(handshake(&server, dns("owndesk.invalid")), own_der);
        // A browser or app opening an IP address sends no name.
        assert_eq!(handshake(&server, ServerName::IpAddress("100.64.0.1".parse::<IpAddr>().unwrap().into())), own_der);
        // Turned off while running: the next connection gets the host's own.
        *named.write().unwrap() = None;
        assert_eq!(handshake(&server, dns("pc.example.ts.net")), own_der);
    }
}
