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
//! permissions) takes effect on its next request, and a stream it no longer
//! may have is cut within a few seconds.
//!
//! What the person at the PC allows is one connection, not a day of them: the
//! token of a device that had to ask lapses soon after its last session ends,
//! and at once if the person clicks Disconnect.
//!
//! A challenge is not kept in a list (which a stranger could fill): it carries
//! the time it was made and this host's own mark, and is checked by those.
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
/// How long a device that had to ask may take to connect, or to connect again
/// after its last session ended (a lost network, an app reopened), before the
/// person at the PC is asked again.
const CONSENT_GRACE: Duration = Duration::from_secs(2 * 60);
/// Told to a viewer whose device was removed.
pub const REMOVED: &str = "This device was removed on the PC.";
/// Told to a viewer whose permissions were reduced while it was connected.
pub const CHANGED: &str = "This device's permissions were changed. Connect again.";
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
    /// The person at the PC was asked, and allowed it.
    asked: bool,
    /// When it was given, or when its device was last seen connected.
    connected: Instant,
}

/// A session, as far as what its device may do goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
    pub device_id: String,
    /// The device may control what it sees.
    pub control: bool,
    /// The device was let in without anyone being asked.
    pub unattended: bool,
    /// Streaming, and not just on its way.
    pub connected: bool,
}

impl Open {
    /// Whether this session has more than the device may have now.
    fn exceeds(&self, now: &store::Perms) -> bool {
        (self.control && !now.control) || (self.unattended && !now.unattended)
    }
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

    /// As a refusal, but counted once however many sessions one click ended.
    fn sent_away(&mut self, now: Instant) {
        if self.wait(now).is_none() {
            self.turned_down(now);
        }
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
    /// Challenges already signed in with, until they would have expired.
    used: HashMap<String, Instant>,
    /// When a sign-in with a stale challenge was last logged.
    stale_logged: Option<Instant>,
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
    let nonce = make_challenge(uptime_ms());
    Json(serde_json::json!({ "nonce": nonce, "fingerprint": FINGERPRINT.get(), "host": host_name() })).into_response()
}

/// Milliseconds since this program first asked. Unlike the clock, nobody can
/// set it.
fn uptime_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// What this host marks its challenges with. New each time it starts.
fn challenge_key() -> &'static ring::hmac::Key {
    static KEY: OnceLock<ring::hmac::Key> = OnceLock::new();
    KEY.get_or_init(|| ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &store::random_bytes::<32>()))
}

/// A challenge: when it was made (8 bytes), 16 random bytes, and this host's
/// mark on both (32 bytes).
fn make_challenge(now_ms: u64) -> String {
    let mut bytes = now_ms.to_be_bytes().to_vec();
    bytes.extend_from_slice(&store::random_bytes::<16>());
    let mark = ring::hmac::sign(challenge_key(), &bytes);
    bytes.extend_from_slice(mark.as_ref());
    store::b64(&bytes)
}

/// Whether this host made `nonce`, less than a minute ago.
fn challenge_is_fresh(nonce: &str, now_ms: u64) -> bool {
    let Ok(bytes) = store::unb64(nonce) else { return false };
    if bytes.len() != 8 + 16 + 32 || ring::hmac::verify(challenge_key(), &bytes[..24], &bytes[24..]).is_err() {
        return false;
    }
    let made = u64::from_be_bytes(bytes[..8].try_into().unwrap_or_default());
    now_ms.checked_sub(made).is_some_and(|age| u128::from(age) < CHALLENGE_TTL.as_millis())
}

impl State {
    /// Marks a challenge as signed in with; false if it already was.
    fn use_challenge(&mut self, nonce: &str, now: Instant) -> bool {
        self.used.retain(|_, expires| *expires > now);
        self.used.insert(nonce.to_string(), now + CHALLENGE_TTL).is_none()
    }

    /// Whether to log a stale challenge: once a minute at most, since anyone
    /// who can reach this host can send them.
    fn log_stale(&mut self, now: Instant) -> bool {
        let due = self.stale_logged.is_none_or(|at| now.duration_since(at) >= Duration::from_secs(60));
        if due {
            self.stale_logged = Some(now);
        }
        due
    }
}

/// A challenge that is too old, was used before, or isn't this host's. Not
/// counted as a failed sign-in: it says nothing about the device, and a slow
/// connection must not get one locked out.
fn stale(ip: IpAddr) -> Response {
    if with_state(|s| s.log_stale(Instant::now())) {
        audit::record(Event::SignInFailed, &format!("sign-in with an unknown or expired challenge (from {ip})"));
    }
    (StatusCode::CONFLICT, "That sign-in took too long. Try again.").into_response()
}

/// A device id from a stranger, made safe to write in the log.
fn loggable(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_alphanumeric() || "-_".contains(*c)).take(32).collect()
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
    if !challenge_is_fresh(&request.nonce, uptime_ms()) {
        return stale(ip);
    }
    let device = store::find_device(&request.device_id).filter(|device| {
        let message = signed_message(&request.nonce, FINGERPRINT.get().map(String::as_str).unwrap_or(""), &device.id);
        match (store::unb64(&device.public_key), store::unb64(&request.signature)) {
            (Ok(key), Ok(signature)) => verify(&key, message.as_bytes(), &signature),
            _ => false,
        }
    });
    let Some(device) = device else {
        failed(ip, Event::SignInFailed, &format!("sign-in as {} failed: an unknown device or a bad signature", loggable(&request.device_id)));
        return (StatusCode::UNAUTHORIZED, "This device is not paired with this PC (or was removed). Pair it again.")
            .into_response();
    };
    // Only a genuine sign-in is remembered, so a stranger can't fill the list.
    if !with_state(|s| s.use_challenge(&request.nonce, Instant::now())) {
        return stale(ip);
    }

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
        let asked = !device.perms.unattended;
        s.tokens.insert(token.clone(), Token { device_id: device.id.clone(), created: now, last_used: now, asked, connected: now });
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
        bearer(parts).and_then(|token| signed_in(&token)).map(Authed).ok_or_else(unauthorised)
    }
}

/// "Sign in first", for a request without a token that still counts.
pub fn unauthorised() -> Response {
    (StatusCode::UNAUTHORIZED, "sign in first").into_response()
}

impl Token {
    fn lapsed(&self, now: Instant) -> bool {
        now.duration_since(self.last_used) >= TOKEN_IDLE || now.duration_since(self.created) >= TOKEN_MAX
    }

    /// Whether it still lets a device with these permissions in without the
    /// person at the PC being asked (again).
    fn covers(&self, unattended: bool, connected: bool, now: Instant) -> bool {
        unattended || (self.asked && (connected || now.duration_since(self.connected) < CONSENT_GRACE))
    }
}

/// The device a session token belongs to, if the token still counts.
fn signed_in(token: &str) -> Option<store::Device> {
    let now = Instant::now();
    let device_id = with_state(|s| {
        if s.tokens.get(token)?.lapsed(now) {
            s.tokens.remove(token);
        }
        s.tokens.get(token).map(|t| t.device_id.clone())
    })?;
    let connected = super::connected(&device_id);
    // Read the device list every time, so revoking a device or changing its
    // permissions applies at once.
    let Some(device) = store::find_device(&device_id) else {
        forget(&device_id);
        return None;
    };
    with_state(|s| {
        let t = s.tokens.get_mut(token)?;
        if !t.covers(device.perms.unattended, connected, now) {
            s.tokens.remove(token);
            return None;
        }
        t.last_used = now;
        if connected {
            t.connected = now;
        }
        Some(())
    })?;
    Some(device)
}

/// Signs a device out: its tokens stop counting.
pub fn forget(device_id: &str) {
    with_state(|s| s.tokens.retain(|_, t| t.device_id != device_id));
}

/// Signs every device out (a phone or Linux host was turned off; a PC's host
/// stops with its process).
#[allow(dead_code)]
pub fn forget_everyone() {
    with_state(|s| s.tokens.clear());
}

/// The person at the PC clicked Disconnect: the device is signed out, and if
/// it has to ask, it waits before it may ask again (as after a Deny).
pub fn turned_away(device_id: &str) {
    forget(device_id);
    with_state(|s| s.asked.entry(device_id.to_string()).or_default().sent_away(Instant::now()));
}

/// The token a request came with, kept by the session it starts. Starting one
/// takes a while; just before it counts, `still_good` says whether the device
/// has been signed out meanwhile. (Goes with `Authed`, which checks the token.)
#[derive(Clone)]
pub struct Pass(String);

impl Pass {
    pub fn still_good(&self) -> bool {
        with_state(|s| s.tokens.contains_key(&self.0))
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Pass {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        bearer(parts).map(Pass).ok_or_else(unauthorised)
    }
}

/// Cuts the streams of a device that has been revoked, or that has lost a
/// permission it is using. Runs for the life of the process.
pub fn watch_revocations() {
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            // App-window sessions the window helper streams, too.
            super::refresh_proxied().await;
            let mut open = super::session::open_sessions();
            open.extend(super::proxied_sessions());
            let mut owners: Vec<&str> = open.iter().map(|o| o.device_id.as_str()).collect();
            owners.sort_unstable();
            owners.dedup();
            for owner in owners {
                let mine = || open.iter().filter(|o| o.device_id == owner);
                let why = match store::find_device(owner) {
                    None => {
                        audit::record(Event::Revoked, &format!("ended the sessions of removed device {owner}"));
                        REMOVED
                    }
                    Some(device) if mine().any(|o| o.exceeds(&device.perms)) => {
                        audit::record(Event::Changed, &format!("ended the sessions of \"{}\" ({owner}): its permissions were reduced", device.name));
                        CHANGED
                    }
                    Some(_) => {
                        // Still connected: what let it in still counts.
                        if mine().any(|o| o.connected) {
                            let now = Instant::now();
                            with_state(|s| {
                                for t in s.tokens.values_mut().filter(|t| t.device_id == owner && !t.lapsed(now)) {
                                    (t.connected, t.last_used) = (now, now);
                                }
                            });
                        }
                        continue;
                    }
                };
                // Signed out first, so it can't start another meanwhile.
                forget(owner);
                super::session::end_device(owner, why);
                super::end_proxied(Some(owner), None, why).await;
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
        // One click on Disconnect that ends three sessions is one refusal.
        let mut clicked = Asked::default();
        for _ in 0..3 {
            clicked.sent_away(t0);
        }
        assert_eq!(clicked.wait(t0), Some(secs(30)));
        // Left alone for an hour, it starts afresh.
        asked.turned_down(t0 + secs(2000 + 3600));
        assert_eq!(asked.wait(t0 + secs(2000 + 3600 + 29)), Some(secs(1)));
    }

    #[test]
    fn a_challenge_counts_once_for_a_minute_and_only_here() {
        let nonce = make_challenge(5_000);
        assert!(challenge_is_fresh(&nonce, 5_000));
        assert!(challenge_is_fresh(&nonce, 64_999));
        assert!(!challenge_is_fresh(&nonce, 65_000)); // a minute old
        assert!(!challenge_is_fresh(&nonce, 4_999)); // from before it was made
        assert_ne!(nonce, make_challenge(5_000));
        // Changed, made up, or empty.
        let mut bytes = store::unb64(&nonce).unwrap();
        bytes[7] ^= 1; // a later time, to make it last longer
        assert!(!challenge_is_fresh(&store::b64(&bytes), 5_000));
        assert!(!challenge_is_fresh(&store::b64(&[0u8; 56]), 5_000));
        assert!(!challenge_is_fresh("", 5_000));
        assert!(!challenge_is_fresh("not base64!", 5_000));

        let (mut state, now) = (State::default(), Instant::now());
        assert!(state.use_challenge(&nonce, now));
        assert!(!state.use_challenge(&nonce, now + Duration::from_secs(30)));
        // Forgotten only once it has expired anyway.
        assert!(state.use_challenge("another", now + CHALLENGE_TTL + Duration::from_secs(31)));
        assert_eq!(state.used.len(), 1);
    }

    #[test]
    fn asking_for_many_challenges_locks_nobody_out() {
        // More than were ever kept at once: the first one still counts.
        let first = make_challenge(1_000);
        for _ in 0..1_000 {
            make_challenge(1_000);
        }
        assert!(challenge_is_fresh(&first, 1_500));
        // Stale ones are logged once a minute, not once each.
        let (mut state, now) = (State::default(), Instant::now());
        assert!(state.log_stale(now));
        assert!(!state.log_stale(now + Duration::from_secs(59)));
        assert!(state.log_stale(now + Duration::from_secs(60)));
    }

    #[test]
    fn an_allowed_connection_is_not_a_day_of_them() {
        let now = Instant::now();
        let at = |secs| now + Duration::from_secs(secs);
        let mut token = Token { device_id: "d".into(), created: now, last_used: now, asked: true, connected: now };
        // Time to connect, and to connect again after a lost network.
        assert!(token.covers(false, false, at(119)));
        assert!(!token.covers(false, false, at(120)));
        // For as long as it is connected.
        assert!(token.covers(false, true, at(3 * 3600)));
        token.connected = at(3 * 3600);
        assert!(token.covers(false, false, at(3 * 3600 + 119)));
        assert!(!token.covers(false, false, at(3 * 3600 + 120)));
        // A device with unattended access isn't asked about at all...
        assert!(token.covers(true, false, at(3600)));
        // ...until that is taken away: nobody has allowed this one.
        token.asked = false;
        assert!(token.covers(true, false, now));
        assert!(!token.covers(false, true, now));
    }

    #[test]
    fn a_session_with_more_than_the_device_may_have_is_noticed() {
        let perms = |control, unattended| store::Perms { control, unattended, clipboard: true, files: true, browse: true };
        let open = |control, unattended| Open { device_id: "d".into(), control, unattended, connected: true };
        assert!(!open(true, true).exceeds(&perms(true, true)));
        assert!(open(true, true).exceeds(&perms(false, true)));
        assert!(open(true, true).exceeds(&perms(true, false)));
        // Given more than it had, or nothing that it used taken away.
        assert!(!open(false, false).exceeds(&perms(true, true)));
        assert!(!open(false, false).exceeds(&perms(false, false)));
        assert!(!open(true, false).exceeds(&perms(true, false)));
    }

    #[test]
    fn a_strangers_device_id_is_cut_down_for_the_log() {
        assert_eq!(loggable("ab12\r\nfake line \u{202e}x"), "ab12fakelinex");
        assert_eq!(loggable(&"a".repeat(100_000)).len(), 32);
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
