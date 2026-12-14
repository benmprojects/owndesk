//! Finding hosts on the local network.
//!
//! A device looking for hosts broadcasts a small question on the network it
//! is on (UDP, port 28080). Every host there that is visible answers the
//! asker directly with its name, its identity (the certificate fingerprint),
//! the port it listens on and what it runs on.
//!
//! Nothing in an answer is trusted; it only says where to look. A device
//! proves a host's identity over TLS before it uses an address found this
//! way, and pairing still needs the code from the host. What an answer gives
//! away is what `/api/hello` already tells anyone on the network who asks the
//! host directly; this lets them find it without knowing its address. A host
//! can be told not to answer (`set_visible`).
//!
//! Only askers the host would accept a connection from are answered, and
//! only a few times a second. A search repeats its question a few times,
//! because a phone asleep on Wi-Fi hears only some broadcasts.
//!
//! The phone host shares this file (see `client/src-tauri/src/phonehost`),
//! and the app uses `find` from it.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

/// The UDP port hosts listen on for the question.
pub const PORT: u16 = 28080;
const VERSION: u32 = 1;
/// The most a question may be; anything longer is not one.
const MAX_QUESTION: usize = 256;
const MAX_ANSWER: usize = 1024;
/// Answers a second, to everybody and to one address.
const PER_SECOND: u32 = 40;
const PER_SECOND_EACH: u32 = 8;
/// When a search asks again, in milliseconds from its start. A phone asleep
/// on Wi-Fi hears only some broadcasts, so one question is not enough. Kept
/// to four questions in any one second, which every host will answer.
const ASK_AGAIN_AT: [u64; 4] = [300, 650, 1050, 1400];

#[derive(Serialize, Deserialize)]
struct Question {
    /// "find"
    owndesk: String,
    v: u32,
    /// Chosen by the asker and repeated in the answer.
    nonce: String,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    /// "here"
    owndesk: String,
    v: u32,
    nonce: String,
    name: String,
    fingerprint: String,
    port: u16,
    os: String,
    version: String,
}

/// A host that answered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Found {
    pub name: String,
    /// What it says its identity is. Proved only by connecting to it.
    pub fingerprint: String,
    /// Where the answer came from.
    pub address: String,
    pub port: u16,
    /// "windows", "android" or "linux".
    pub os: String,
    pub version: String,
}

// ── whether this host answers ───────────────────────────────────────────────

fn hidden_marker() -> PathBuf {
    super::store::data_dir().join("hidden-on-network")
}

/// Whether this host answers devices looking for hosts. It does unless it has
/// been told not to.
pub fn visible() -> bool {
    !hidden_marker().exists()
}

pub fn set_visible(on: bool) -> anyhow::Result<()> {
    if on {
        match std::fs::remove_file(hidden_marker()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    } else {
        super::store::write_atomic(&hidden_marker(), b"hidden")
    }
}

// ── the host's side ─────────────────────────────────────────────────────────

/// What this host says about itself.
struct Me {
    name: String,
    fingerprint: String,
    port: u16,
}

/// Keeps the answers to a few a second, so the host can't be made to flood
/// an address somebody else put on a question.
#[derive(Default)]
struct Limiter {
    second: Option<Instant>,
    all: u32,
    each: HashMap<IpAddr, u32>,
}

impl Limiter {
    fn allow(&mut self, from: IpAddr, now: Instant) -> bool {
        if self.second.is_none_or(|start| now.duration_since(start) >= Duration::from_secs(1)) {
            self.second = Some(now);
            self.all = 0;
            self.each.clear();
        }
        let each = self.each.entry(from).or_insert(0);
        if self.all >= PER_SECOND || *each >= PER_SECOND_EACH {
            return false;
        }
        self.all += 1;
        *each += 1;
        true
    }
}

fn plain_token(text: &str, most: usize) -> bool {
    !text.is_empty() && text.len() <= most && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The answer to one packet, if it is a question this host should answer.
fn answer(packet: &[u8], from: IpAddr, me: &Me, limiter: &mut Limiter, now: Instant) -> Option<Vec<u8>> {
    if packet.len() > MAX_QUESTION || !super::tls::allowed_peer(from) {
        return None;
    }
    let question: Question = serde_json::from_slice(packet).ok()?;
    if question.owndesk != "find" || question.v < 1 || !plain_token(&question.nonce, 64) {
        return None;
    }
    if !limiter.allow(from, now) {
        return None;
    }
    serde_json::to_vec(&Answer {
        owndesk: "here".into(),
        v: VERSION,
        nonce: question.nonce,
        name: me.name.clone(),
        fingerprint: me.fingerprint.clone(),
        port: me.port,
        os: std::env::consts::OS.into(),
        version: env!("CARGO_PKG_VERSION").into(),
    })
    .ok()
}

static LISTENING: AtomicBool = AtomicBool::new(false);

/// Whether the discovery port is open, so questions reach this host at all.
pub fn listening() -> bool {
    LISTENING.load(Ordering::Relaxed)
}

/// Answers devices looking for hosts, for as long as the host runs.
/// `port` is the one the host accepts connections on. If the discovery port
/// can't be opened (something else has it), it is tried again every minute;
/// the host works without it.
pub async fn serve(port: u16) {
    let mut complained = false;
    loop {
        match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT)).await {
            Ok(socket) => {
                complained = false;
                LISTENING.store(true, Ordering::Relaxed);
                answer_on(&socket, port).await;
                LISTENING.store(false, Ordering::Relaxed);
            }
            Err(e) => {
                if !complained {
                    eprintln!("Devices can't find this host by searching the network: UDP port {PORT} could not be opened ({e}).");
                    complained = true;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

async fn answer_on(socket: &UdpSocket, port: u16) {
    let mut packet = [0u8; MAX_QUESTION + 1];
    let mut limiter = Limiter::default();
    loop {
        let (len, from) = match socket.recv_from(&mut packet).await {
            Ok(got) => got,
            // Windows reports an earlier answer that nobody was listening
            // for as an error on the next read.
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
            Err(_) => return,
        };
        let Some(fingerprint) = super::auth::FINGERPRINT.get() else { continue };
        let me = Me { name: super::store::host_name(), fingerprint: fingerprint.clone(), port };
        let Some(reply) = answer(&packet[..len], from.ip(), &me, &mut limiter, Instant::now()) else { continue };
        if visible() {
            let _ = socket.send_to(&reply, from).await;
        }
    }
}

// ── the asker's side ────────────────────────────────────────────────────────

/// Reads one answer. `from` is where it came from; `nonce` the one asked with.
fn read_answer(packet: &[u8], from: SocketAddr, nonce: &str) -> Option<Found> {
    let IpAddr::V4(address) = from.ip() else { return None };
    if packet.len() > MAX_ANSWER || address.is_unspecified() || !super::tls::allowed_peer(from.ip()) {
        return None;
    }
    let answer: Answer = serde_json::from_slice(packet).ok()?;
    // A fingerprint is a SHA-256 in base64url: 43 characters.
    if answer.owndesk != "here" || answer.nonce != nonce || answer.port == 0 || answer.fingerprint.len() != 43 || !plain_token(&answer.fingerprint, 43) {
        return None;
    }
    let name: String = answer.name.chars().filter(|c| !c.is_control()).take(64).collect::<String>().trim().to_string();
    let version: String = answer.version.chars().filter(|c| c.is_ascii_alphanumeric() || ".-+".contains(*c)).take(24).collect();
    Some(Found {
        name: if name.is_empty() { "OwnDesk host".into() } else { name },
        fingerprint: answer.fingerprint,
        address: address.to_string(),
        port: answer.port,
        os: match answer.os.as_str() {
            "android" => "android".into(),
            "linux" => "linux".into(),
            _ => "windows".into(),
        },
        version,
    })
}

/// Asks the local network which hosts are there.
///
/// `sources` are this device's own addresses, one for each network it is on,
/// each with that network's broadcast address if it is known; with none, the
/// system picks the network. Waits `wait` for answers, or until the host with
/// the fingerprint `want` has answered. A host is listed once, at the address
/// its first answer came from.
#[allow(dead_code)] // the app's side; the PC host only answers
pub async fn find(sources: &[(Ipv4Addr, Option<Ipv4Addr>)], want: Option<&str>, wait: Duration) -> Vec<Found> {
    find_on(PORT, sources, want, wait).await
}

async fn find_on(port: u16, sources: &[(Ipv4Addr, Option<Ipv4Addr>)], want: Option<&str>, wait: Duration) -> Vec<Found> {
    let nonce = super::store::b64(&super::store::random_bytes::<12>());
    let Ok(question) = serde_json::to_vec(&Question { owndesk: "find".into(), v: VERSION, nonce: nonce.clone() }) else { return Vec::new() };
    let unspecified = [(Ipv4Addr::UNSPECIFIED, None)];
    let sources = if sources.is_empty() { &unspecified[..] } else { sources };
    let (heard, mut answers) = tokio::sync::mpsc::unbounded_channel::<Found>();
    let mut listeners = tokio::task::JoinSet::new();
    for (source, broadcast) in sources {
        let Ok(socket) = UdpSocket::bind((*source, 0)).await else { continue };
        if socket.set_broadcast(true).is_err() {
            continue;
        }
        let mut sent = socket.send_to(&question, (Ipv4Addr::BROADCAST, port)).await.is_ok();
        if let Some(broadcast) = broadcast.filter(|b| *b != Ipv4Addr::BROADCAST) {
            sent |= socket.send_to(&question, (broadcast, port)).await.is_ok();
        }
        if !sent {
            continue;
        }
        let (heard, nonce, question, broadcast) = (heard.clone(), nonce.clone(), question.clone(), *broadcast);
        let started = tokio::time::Instant::now();
        listeners.spawn(async move {
            let mut packet = [0u8; MAX_ANSWER + 1];
            let mut asked = 0;
            loop {
                // Listens, and asks again when it is time to.
                let again = async {
                    match ASK_AGAIN_AT.get(asked) {
                        Some(at) => tokio::time::sleep_until(started + Duration::from_millis(*at)).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = again => {
                        // By turns to everyone and to this network's own
                        // broadcast address, where that is known.
                        let to = broadcast.filter(|_| asked % 2 == 1).unwrap_or(Ipv4Addr::BROADCAST);
                        let _ = socket.send_to(&question, (to, port)).await;
                        asked += 1;
                    }
                    got = socket.recv_from(&mut packet) => match got {
                        Ok((len, from)) => {
                            if let Some(found) = read_answer(&packet[..len], from, &nonce) {
                                if heard.send(found).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                        Err(_) => return,
                    },
                }
            }
        });
    }
    drop(heard);
    let mut found: Vec<Found> = Vec::new();
    let deadline = tokio::time::sleep(wait);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            answer = answers.recv() => match answer {
                Some(host) => {
                    let wanted = want == Some(host.fingerprint.as_str());
                    if !found.iter().any(|known| known.fingerprint == host.fingerprint) {
                        found.push(host);
                    }
                    if wanted {
                        break;
                    }
                }
                None => break, // nothing could be sent anywhere
            },
            _ = &mut deadline => break,
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const FINGERPRINT: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ";

    fn me() -> Me {
        Me { name: "Study PC".into(), fingerprint: FINGERPRINT.into(), port: 8080 }
    }

    fn question(nonce: &str) -> Vec<u8> {
        serde_json::to_vec(&Question { owndesk: "find".into(), v: VERSION, nonce: nonce.into() }).unwrap()
    }

    fn lan(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, last))
    }

    #[test]
    fn a_question_is_answered_and_the_answer_read() {
        let mut limiter = Limiter::default();
        let reply = answer(&question("abc_DEF-123"), lan(20), &me(), &mut limiter, Instant::now()).expect("answered");
        let from = SocketAddr::new(lan(10), PORT);
        let found = read_answer(&reply, from, "abc_DEF-123").expect("read");
        assert_eq!(found.name, "Study PC");
        assert_eq!(found.fingerprint, FINGERPRINT);
        assert_eq!(found.address, "192.168.1.10");
        assert_eq!(found.port, 8080);
        assert_eq!(found.version, env!("CARGO_PKG_VERSION"));
        // An answer to somebody else's question is not ours.
        assert!(read_answer(&reply, from, "another").is_none());
        // Nor is one from outside the local network.
        assert!(read_answer(&reply, "8.8.8.8:28080".parse().unwrap(), "abc_DEF-123").is_none());
    }

    #[test]
    fn only_real_questions_from_the_local_network_are_answered() {
        let mut limiter = Limiter::default();
        let now = Instant::now();
        assert!(answer(b"hello", lan(20), &me(), &mut limiter, now).is_none());
        assert!(answer(br#"{"owndesk":"here","v":1,"nonce":"abc"}"#, lan(20), &me(), &mut limiter, now).is_none());
        assert!(answer(br#"{"owndesk":"find","v":1,"nonce":""}"#, lan(20), &me(), &mut limiter, now).is_none());
        assert!(answer(br#"{"owndesk":"find","v":1,"nonce":"a b"}"#, lan(20), &me(), &mut limiter, now).is_none());
        assert!(answer(&question(&"n".repeat(65)), lan(20), &me(), &mut limiter, now).is_none());
        let long = format!(r#"{{"owndesk":"find","v":1,"nonce":"abc","pad":"{}"}}"#, "x".repeat(300));
        assert!(answer(long.as_bytes(), lan(20), &me(), &mut limiter, now).is_none());
        assert!(answer(&question("abc"), "8.8.8.8".parse().unwrap(), &me(), &mut limiter, now).is_none());
        // A later version of the question is still answered.
        assert!(answer(br#"{"owndesk":"find","v":2,"nonce":"abc","more":1}"#, lan(20), &me(), &mut limiter, now).is_some());
    }

    #[test]
    fn answers_are_kept_to_a_few_a_second() {
        let mut limiter = Limiter::default();
        let start = Instant::now();
        let asked = |limiter: &mut Limiter, from: u8, at: Instant| answer(&question("abc"), lan(from), &me(), limiter, at).is_some();
        // One address gets a few...
        let got = (0..20).filter(|_| asked(&mut limiter, 20, start)).count();
        assert_eq!(got, PER_SECOND_EACH as usize);
        // ...everybody together gets some more, and then no one gets any.
        let got = (21..=60).filter(|from| asked(&mut limiter, *from, start)).count();
        assert_eq!(got, (PER_SECOND - PER_SECOND_EACH) as usize);
        assert!(!asked(&mut limiter, 99, start));
        // A second later they are answered again.
        assert!(asked(&mut limiter, 20, start + Duration::from_secs(1)));
    }

    #[test]
    fn an_answer_that_is_not_one_is_ignored() {
        let from = SocketAddr::new(lan(10), PORT);
        let with = |change: &dyn Fn(&mut Answer)| {
            let mut a = Answer { owndesk: "here".into(), v: 1, nonce: "abc".into(), name: "PC".into(), fingerprint: FINGERPRINT.into(), port: 8080, os: "windows".into(), version: "1.0.0".into() };
            change(&mut a);
            read_answer(&serde_json::to_vec(&a).unwrap(), from, "abc")
        };
        assert!(with(&|_| {}).is_some());
        assert!(with(&|a| a.port = 0).is_none());
        assert!(with(&|a| a.fingerprint = "short".into()).is_none());
        assert!(with(&|a| a.fingerprint = format!("{}/", &FINGERPRINT[..42])).is_none());
        assert!(with(&|a| a.owndesk = "find".into()).is_none());
        // A name is cut to size and loses anything that isn't text.
        let found = with(&|a| a.name = format!("\u{7}Den\n{}", "x".repeat(200))).unwrap();
        assert!(found.name.starts_with("Den") && found.name.chars().count() <= 64);
        assert_eq!(with(&|a| a.name = " \t ".into()).unwrap().name, "OwnDesk host");
        assert_eq!(with(&|a| a.os = "plan9".into()).unwrap().os, "windows");
        assert_eq!(with(&|a| a.os = "android".into()).unwrap().os, "android");
        assert_eq!(with(&|a| a.os = "linux".into()).unwrap().os, "linux");
    }

    #[tokio::test]
    async fn a_host_on_this_machine_is_found() {
        // A host on a port of its own, asked directly instead of by broadcast.
        let host = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = host.local_addr().unwrap().port();
        let serving = tokio::spawn(async move {
            let mut packet = [0u8; MAX_QUESTION + 1];
            let mut limiter = Limiter::default();
            loop {
                let (len, from) = host.recv_from(&mut packet).await.unwrap();
                if let Some(reply) = answer(&packet[..len], from.ip(), &me(), &mut limiter, Instant::now()) {
                    host.send_to(&reply, from).await.unwrap();
                }
            }
        });
        let found = find_on(port, &[(Ipv4Addr::LOCALHOST, Some(Ipv4Addr::LOCALHOST))], Some(FINGERPRINT), Duration::from_secs(5)).await;
        serving.abort();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].address, "127.0.0.1");
        assert_eq!(found[0].fingerprint, FINGERPRINT);
    }
}
