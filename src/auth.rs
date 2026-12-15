//! Pairing and sign-in.
//!
//! * **Pairing** (`POST /api/pair`): a device presents the one-time code from
//!   the host's QR code plus its Ed25519 public key. The host records the
//!   device with the permissions chosen when the code was made.
//! * **Sign-in** (`GET /api/challenge`, then `POST /api/auth`): the device
//!   signs a fresh random challenge, bound to this host's certificate
//!   fingerprint, with its private key. If the device may not connect
//!   unattended, the person at the PC is asked first. The answer is a session
//!   token for the other API calls (`Authorization: Bearer <token>`).
//!
//! Nothing secret is ever replayable: challenges are single-use and expire in
//! a minute, and tokens live only in memory. Revoking a device (or changing its
//! permissions) takes effect on its next request, and a revoked device's
//! stream is cut within a few seconds.
//!
//! Repeated failures from one address lock that address out for a while.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, FromRequestParts, Json};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::audit::{self, Event};
use super::{consent, store};

const CHALLENGE_TTL: Duration = Duration::from_secs(60);
const TOKEN_IDLE: Duration = Duration::from_secs(15 * 60);
const TOKEN_MAX: Duration = Duration::from_secs(12 * 60 * 60);
const MAX_FAILURES: u32 = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(10 * 60);
const LOCKOUT: Duration = Duration::from_secs(15 * 60);
const MAX_PENDING_CHALLENGES: usize = 256;
/// The one address that takes its session token from `?token=`.
pub const DOWNLOAD_PATH: &str = "/download/owndesk.exe";

/// This host's certificate fingerprint and name, set at startup.
pub static FINGERPRINT: OnceLock<String> = OnceLock::new();

fn host_name() -> String {
    store::host_name()
}

struct Token {
    device_id: String,
    created: Instant,
    last_used: Instant,
}

#[derive(Default)]
struct Failures {
    count: u32,
    since: Option<Instant>,
    locked_until: Option<Instant>,
}

/// How often a device that needs the person's say-so has been turned down
/// lately (refused, or left unanswered), and when it may ask again.
#[derive(Default)]
struct Asked {
    turned_down: u32,
    last: Option<Instant>,
}

impl Asked {
    /// Waits between questions after the first, second, third... refusal.
    const WAITS: [Duration; 4] =
        [Duration::from_secs(30), Duration::from_secs(2 * 60), Duration::from_secs(5 * 60), Duration::from_secs(15 * 60)];
    /// A device left alone this long starts afresh.
    const FORGIVEN: Duration = Duration::from_secs(60 * 60);

    fn turned_down(&mut self, now: Instant) {
        if self.last.is_some_and(|last| now.duration_since(last) >= Self::FORGIVEN) {
            self.turned_down = 0;
        }
        self.turned_down += 1;
        self.last = Some(now);
    }

    /// How much longer the device must wait, if at all.
    fn wait(&self, now: Instant) -> Option<Duration> {
        let since = now.duration_since(self.last?);
        let wait = Self::WAITS[(self.turned_down.max(1) as usize - 1).min(Self::WAITS.len() - 1)];
        (self.turned_down > 0 && since < wait).then(|| wait - since)
    }
}

#[derive(Default)]
struct State {
    challenges: HashMap<String, Instant>,
    tokens: HashMap<String, Token>,
    failures: HashMap<IpAddr, Failures>,
    asked: HashMap<String, Asked>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(State::default))
}

// ── lockout ─────────────────────────────────────────────────────────────────

impl State {
    fn locked(&mut self, ip: IpAddr, now: Instant) -> bool {
        match self.failures.get(&ip).and_then(|f| f.locked_until) {
            Some(until) if until > now => true,
            Some(_) => {
                self.failures.remove(&ip);
                false
            }
            None => false,
        }
    }

    /// Counts a failure; returns true if this one triggered a lockout.
    fn fail(&mut self, ip: IpAddr, now: Instant) -> bool {
        let entry = self.failures.entry(ip).or_default();
        if entry.since.is_none_or(|since| now.duration_since(since) > FAILURE_WINDOW) {
            entry.count = 0;
            entry.since = Some(now);
        }
        entry.count += 1;
        if entry.count >= MAX_FAILURES {
            entry.locked_until = Some(now + LOCKOUT);
            return true;
        }
        false
    }
}

fn too_many() -> Response {
    (StatusCode::TOO_MANY_REQUESTS, "Too many failed attempts from this address. Try again in 15 minutes.").into_response()
}

fn check_locked(ip: IpAddr) -> Option<Response> {
    with_state(|s| s.locked(ip, Instant::now())).then(too_many)
}

fn failed(ip: IpAddr, event: Event, detail: &str) {
    audit::record(event, &format!("{detail} (from {ip})"));
    if with_state(|s| s.fail(ip, Instant::now())) {
        audit::record(Event::LockedOut, &format!("{ip} locked out for 15 minutes after {MAX_FAILURES} failures"));
    }
}

// ── pairing ─────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct PairRequest {
    code: String,
    name: String,
    /// Ed25519 public key (32 bytes), base64url.
    public_key: String,
}

pub async fn pair(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    axum::Extension(route): axum::Extension<super::tls::Route>,
    Json(request): Json<PairRequest>,
) -> Response {
    let ip = peer.ip();
    if let Some(locked) = check_locked(ip) {
        return locked;
    }
    let key = match store::unb64(&request.public_key) {
        Ok(key) if key.len() == 32 => key,
        _ => return (StatusCode::BAD_REQUEST, "the public key must be 32 bytes of base64url").into_response(),
    };
    let Some(perms) = store::take_pairing(&request.code) else {
        failed(ip, Event::PairingFailed, "pairing with a wrong or expired code");
        return (StatusCode::FORBIDDEN, "That pairing code is wrong, already used or expired. Make a new one on the PC.")
            .into_response();
    };
    let name = store::clean_name(&request.name);
    let id = store::device_id(&key);
    let device = store::Device {
        id: id.clone(),
        name: name.clone(),
        public_key: store::b64(&key),
        perms,
        paired: store::now_secs(),
        last_seen: None,
        last_ip: Some(ip.to_string()),
    };
    let saved = store::update_devices(|devices| {
        devices.retain(|d| d.id != id);
        devices.push(device);
        Ok(())
    });
    if let Err(e) = saved {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response();
    }
    audit::record(Event::Paired, &format!("paired \"{name}\" ({id}) from {ip}{} with {}", route.note(), perms.describe()));
    Json(serde_json::json!({
        "device_id": id,
        "host": host_name(),
        "fingerprint": FINGERPRINT.get(),
        "perms": perms,
        // How to reach this host away from its network, if it can be.
        "rendezvous": super::rendezvous::for_devices(),
    }))
    .into_response()
}

/// Unauthenticated "are you there": lets an app show a paired host as online.
/// Says nothing an unpaired device couldn't learn from the TLS handshake.
pub async fn hello() -> Response {
    Json(serde_json::json!({
        "app": "owndesk",
        "host": host_name(),
        "fingerprint": FINGERPRINT.get(),
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
    }))
    .into_response()
}

// ── sign-in ─────────────────────────────────────────────────────────────────

pub async fn challenge(ConnectInfo(peer): ConnectInfo<SocketAddr>) -> Response {
    if let Some(locked) = check_locked(peer.ip()) {
        return locked;
    }
    let nonce = store::b64(&store::random_bytes::<32>());
    with_state(|s| {
        let now = Instant::now();
        s.challenges.retain(|_, expires| *expires > now);
        if s.challenges.len() < MAX_PENDING_CHALLENGES {
            s.challenges.insert(nonce.clone(), now + CHALLENGE_TTL);
        }
    });
    Json(serde_json::json!({ "nonce": nonce, "fingerprint": FINGERPRINT.get(), "host": host_name() })).into_response()
}

/// The exact bytes a device signs to sign in.
pub fn signed_message(nonce: &str, fingerprint: &str, device_id: &str) -> String {
    format!("owndesk-auth-v1\n{nonce}\n{fingerprint}\n{device_id}")
}

fn verify(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key)
        .verify(message, signature)
        .is_ok()
}

#[derive(Deserialize)]
pub struct AuthRequest {
    device_id: String,
    nonce: String,
    /// Ed25519 signature of `signed_message`, base64url.
    signature: String,
}

/// Only one consent prompt at a time.
static CONSENT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn sign_in(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    axum::Extension(route): axum::Extension<super::tls::Route>,
    Json(request): Json<AuthRequest>,
) -> Response {
    let ip = peer.ip();
    if let Some(locked) = check_locked(ip) {
        return locked;
    }
    let fresh = with_state(|s| s.challenges.remove(&request.nonce).is_some_and(|expires| expires > Instant::now()));
    let device = store::find_device(&request.device_id);
    let genuine = fresh
        && device.as_ref().is_some_and(|device| {
            let message = signed_message(&request.nonce, FINGERPRINT.get().map(String::as_str).unwrap_or(""), &device.id);
            match (store::unb64(&device.public_key), store::unb64(&request.signature)) {
                (Ok(key), Ok(signature)) => verify(&key, message.as_bytes(), &signature),
                _ => false,
            }
        });
    let Some(device) = device.filter(|_| genuine) else {
        let why = if !fresh { "an unknown or expired challenge" } else { "an unknown device or a bad signature" };
        failed(ip, Event::SignInFailed, &format!("sign-in as {} failed: {why}", request.device_id));
        return (StatusCode::UNAUTHORIZED, "This device is not paired with this PC (or was removed). Pair it again.")
            .into_response();
    };

    if !device.perms.unattended {
        let _one_at_a_time = CONSENT.lock().await;
        // A device that was just turned down may not put the question on the
        // person's screen again straight away, and waits longer each time.
        if let Some(wait) = with_state(|s| s.asked.get(&device.id).and_then(|asked| asked.wait(Instant::now()))) {
            let minutes = wait.as_secs().div_ceil(60);
            return (
                StatusCode::TOO_MANY_REQUESTS,
                format!("The person at the PC did not allow the last request. You can ask again in {minutes} min."),
            )
                .into_response();
        }
        let (name, control) = (device.name.clone(), device.perms.control);
        let answer = tokio::task::spawn_blocking(move || consent::ask(&name, control))
            .await
            .unwrap_or(consent::Answer::NoAnswer);
        with_state(|s| match answer {
            consent::Answer::Allowed => {
                s.asked.remove(&device.id);
            }
            // Nobody saw a question, so there is nothing to wear out.
            consent::Answer::NobodySignedIn => {}
            consent::Answer::Refused | consent::Answer::NoAnswer => s.asked.entry(device.id.clone()).or_default().turned_down(Instant::now()),
        });
        if answer != consent::Answer::Allowed {
            audit::record(Event::ConsentRefused, &format!("\"{}\" ({}) from {ip}: {answer:?}", device.name, device.id));
            return (StatusCode::FORBIDDEN, answer.explain()).into_response();
        }
        audit::record(Event::ConsentGiven, &format!("\"{}\" ({}) from {ip}", device.name, device.id));
    }

    let token = store::b64(&store::random_bytes::<32>());
    with_state(|s| {
        let now = Instant::now();
        s.tokens.retain(|_, t| now.duration_since(t.last_used) < TOKEN_IDLE && now.duration_since(t.created) < TOKEN_MAX);
        s.tokens.insert(token.clone(), Token { device_id: device.id.clone(), created: now, last_used: now });
    });
    // If the device was removed a moment ago, this fails and saves nothing.
    let _ = store::update_devices(|devices| {
        let entry = store::lookup(devices, &device.id)?;
        entry.last_seen = Some(store::now_secs());
        entry.last_ip = Some(ip.to_string());
        Ok(())
    });
    audit::record(
        Event::SignedIn,
        &format!("\"{}\" ({}) from {ip}{} with {}", device.name, device.id, route.note(), device.perms.describe()),
    );
    Json(serde_json::json!({
        "token": token,
        "name": device.name,
        "perms": device.perms,
        // Paired devices learn (and keep up with) how to reach this host
        // away from its network.
        "rendezvous": super::rendezvous::for_devices(),
        // How to wake this host when it is asleep (its network adapters).
        // Only paired devices are told, never strangers on the network.
        "wake": super::wake_addresses(),
    }))
    .into_response()
}

// ── authenticated requests ──────────────────────────────────────────────────

/// A signed-in device, with its permissions as they stand right now.
pub struct Authed(pub store::Device);

fn bearer(parts: &Parts) -> Option<String> {
    if let Some(value) = parts.headers.get("authorization").and_then(|v| v.to_str().ok()) {
        return value.strip_prefix("Bearer ").map(|t| t.trim().to_string());
    }
    // A browser download cannot set a header, so `?token=` works too, but for
    // that one address only: anywhere else it would invite tokens into
    // browser history and pasted links.
    if parts.uri.path() != DOWNLOAD_PATH {
        return None;
    }
    parts.uri.query()?.split('&').find_map(|pair| pair.strip_prefix("token=").map(str::to_string))
}

impl<S: Send + Sync> FromRequestParts<S> for Authed {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let unauthorised = || (StatusCode::UNAUTHORIZED, "sign in first").into_response();
        let token = bearer(parts).ok_or_else(unauthorised)?;
        let device_id = with_state(|s| {
            let now = Instant::now();
            let t = s.tokens.get_mut(&token)?;
            if now.duration_since(t.last_used) >= TOKEN_IDLE || now.duration_since(t.created) >= TOKEN_MAX {
                s.tokens.remove(&token);
                return None;
            }
            t.last_used = now;
            Some(t.device_id.clone())
        })
        .ok_or_else(unauthorised)?;
        // Read the device list every time, so revoking a device or changing its
        // permissions applies at once.
        match store::find_device(&device_id) {
            Some(device) => Ok(Authed(device)),
            None => {
                with_state(|s| s.tokens.retain(|_, t| t.device_id != device_id));
                Err(unauthorised())
            }
        }
    }
}

/// Cuts the stream of a device that has been revoked. Runs for the life of the
/// process.
pub fn watch_revocations() {
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            for owner in super::session::active_owners() {
                if store::find_device(&owner).is_none() {
                    audit::record(Event::Revoked, &format!("ended the sessions of removed device {owner}"));
                    super::session::end_device(&owner, "This device was removed on the PC.");
                    with_state(|s| s.tokens.retain(|_, t| t.device_id != owner));
                }
            }
            // App-window sessions the window helper streams for the device.
            for owner in super::proxied_owners() {
                if store::find_device(&owner).is_none() {
                    audit::record(Event::Revoked, &format!("ended the app-window sessions of removed device {owner}"));
                    super::end_proxied(Some(&owner), None).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_that_is_turned_down_waits_longer_each_time() {
        let t0 = Instant::now();
        let secs = Duration::from_secs;
        let mut asked = Asked::default();
        assert_eq!(asked.wait(t0), None); // never turned down
        asked.turned_down(t0);
        assert_eq!(asked.wait(t0 + secs(10)), Some(secs(20)));
        assert_eq!(asked.wait(t0 + secs(30)), None);
        asked.turned_down(t0 + secs(30));
        assert_eq!(asked.wait(t0 + secs(60)), Some(secs(90)));
        asked.turned_down(t0 + secs(200));
        asked.turned_down(t0 + secs(600));
        asked.turned_down(t0 + secs(2000)); // the fifth: the longest wait, not past the end of the list
        assert_eq!(asked.wait(t0 + secs(2000)), Some(secs(15 * 60)));
        assert_eq!(asked.wait(t0 + secs(2000 + 15 * 60)), None);
        // Left alone for an hour, it starts afresh.
        asked.turned_down(t0 + secs(2000 + 3600));
        assert_eq!(asked.wait(t0 + secs(2000 + 3600 + 29)), Some(secs(1)));
    }

    #[test]
    fn five_failures_lock_an_address_out() {
        let mut state = State::default();
        let ip: IpAddr = "192.168.1.9".parse().unwrap();
        let other: IpAddr = "192.168.1.10".parse().unwrap();
        let t0 = Instant::now();
        for i in 0..4 {
            assert!(!state.fail(ip, t0 + Duration::from_secs(i)));
        }
        assert!(!state.locked(ip, t0));
        assert!(state.fail(ip, t0 + Duration::from_secs(5)));
        assert!(state.locked(ip, t0 + Duration::from_secs(6)));
        assert!(!state.locked(other, t0 + Duration::from_secs(6)));
        // The lockout lifts after 15 minutes.
        assert!(!state.locked(ip, t0 + LOCKOUT + Duration::from_secs(10)));
    }

    #[test]
    fn failures_spread_out_do_not_lock() {
        let mut state = State::default();
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let t0 = Instant::now();
        for i in 0..10u64 {
            assert!(!state.fail(ip, t0 + FAILURE_WINDOW * (i as u32) + Duration::from_secs(i)));
        }
    }

    #[test]
    fn signatures_are_checked_against_the_exact_message() {
        use ring::signature::KeyPair;
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let public = pair.public_key().as_ref().to_vec();
        let message = signed_message("n0nce", "fp", &store::device_id(&public));
        let signature = pair.sign(message.as_bytes());
        assert!(verify(&public, message.as_bytes(), signature.as_ref()));
        // Another host's fingerprint, or another challenge, does not verify.
        let elsewhere = signed_message("n0nce", "other-fp", &store::device_id(&public));
        assert!(!verify(&public, elsewhere.as_bytes(), signature.as_ref()));
        let replay = signed_message("another", "fp", &store::device_id(&public));
        assert!(!verify(&public, replay.as_bytes(), signature.as_ref()));
    }
}
