//! A WebRTC peer inside the app, for web views that have none of their own.
//!
//! The viewer page normally makes the video connection itself
//! (`RTCPeerConnection`). The web view a Linux app gets (WebKitGTK) is built
//! without it on Debian and Ubuntu, though it can still decode H.264 and Opus
//! when handed them (WebCodecs). So here the app makes the connection: it
//! offers to receive the host's video and sound, takes them in as RTP, puts
//! the pictures back together and passes them to the page, which decodes and
//! shows them. The page drives it through a small stand-in for
//! `RTCPeerConnection` (see "a peer made by the app" in web/index.html), so
//! the rest of the viewer is the same on every system.
//!
//! Nothing about trust changes: the offer and answer still go through
//! `host_request`, over HTTPS pinned to the host's certificate, and the media
//! is DTLS-SRTP to the fingerprints in them.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use rtc::interceptor::Registry;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp::codec::h264::H264Packet;
use rtc::rtp::packetizer::Depacketizer;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind};
use rtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use rtc::statistics::StatsSelector;
use rtc::statistics::report::RTCStatsReportEntry;
use serde_json::{Value, json};
use tauri::ipc::{Channel, InvokeResponseBody};
use tokio::sync::{Notify, mpsc, oneshot};
use webrtc::data_channel::DataChannelEvent;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceGatheringState,
    RTCIceServer, RTCPeerConnectionState, RTCSessionDescription, register_default_interceptors,
};
use webrtc::runtime::{Runtime, default_runtime};

use crate::fail;

// ── putting pictures back together ───────────────────────────────────────

/// How long a missing packet is waited for (the host is asked to send it
/// again) before the picture it belongs to is given up.
const GAP_WAIT: Duration = Duration::from_millis(120);
/// More packets than this held back means something is badly wrong.
const MAX_HELD: usize = 600;

struct Held {
    time: u32,
    last: bool,
    payload: Bytes,
}

/// One whole picture, as the decoder takes it (H.264, Annex B).
#[derive(Debug, PartialEq)]
pub(crate) struct Picture {
    pub key: bool,
    /// The RTP time (90 kHz).
    pub time: u32,
    pub data: Vec<u8>,
}

/// Takes RTP packets as they arrive (late, doubled or out of order) and
/// gives back whole pictures, in order, as soon as each is complete. The last
/// packet of a picture is marked, so a picture does not wait for the next
/// one to start: on a still screen the next one may be a long time coming.
///
/// After a loss it cannot repair, it gives nothing until the next key
/// picture (the ones before it would only smear), and says to ask for one.
pub(crate) struct Assembler {
    held: BTreeMap<u64, Held>,
    /// The first packet of the next picture.
    next: Option<u64>,
    /// Lost its place: the next picture starts after the next marked packet.
    adrift: bool,
    latest: Option<(u16, u64)>,
    waiting_for_key: bool,
    gap_since: Option<Instant>,
    unpacker: H264Packet,
    /// The latest parameter sets, for key pictures sent without them.
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    pub lost: u64,
}

const START: [u8; 4] = [0, 0, 0, 1];

/// The NAL units in Annex B data: (type, bytes without the start code).
fn nal_units(data: &[u8]) -> Vec<(u8, &[u8])> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::with_capacity(starts.len());
    for (n, &(_, body)) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |&(code, _)| code);
        // A four-byte start code's first zero belongs to it, not to this unit.
        if n + 1 < starts.len() && end > body && data[end - 1] == 0 {
            end -= 1;
        }
        if end > body {
            units.push((data[body] & 31, &data[body..end]));
        }
    }
    units
}

impl Assembler {
    pub fn new() -> Self {
        Assembler {
            held: BTreeMap::new(),
            next: None,
            adrift: false,
            latest: None,
            waiting_for_key: true,
            gap_since: None,
            unpacker: H264Packet::default(),
            sps: None,
            pps: None,
            lost: 0,
        }
    }

    /// Sequence numbers wrap at 65536; this counts on past that.
    fn place(&mut self, sequence: u16) -> u64 {
        let place = match self.latest {
            None => 1 << 32,
            Some((last, at)) => at.wrapping_add_signed(i64::from(sequence.wrapping_sub(last) as i16)),
        };
        if self.latest.is_none_or(|(_, at)| place > at) {
            self.latest = Some((sequence, place));
        }
        place
    }

    /// The decoder has lost its place (the page says so): start from a key picture.
    pub fn start_over(&mut self) {
        self.waiting_for_key = true;
    }

    /// One packet in. Whole pictures out, and whether to ask the host for a
    /// key picture.
    pub fn push(&mut self, now: Instant, sequence: u16, time: u32, last: bool, payload: Bytes) -> (Vec<Picture>, bool) {
        let place = self.place(sequence);
        let mut ask = false;
        if self.adrift {
            if last {
                self.adrift = false;
                self.next = Some(place + 1);
                self.held.retain(|&at, _| at > place);
            }
            return (Vec::new(), true);
        }
        if self.next.is_some_and(|next| place < next) {
            return (Vec::new(), false);
        }
        self.held.entry(place).or_insert(Held { time, last, payload });
        if self.next.is_none() {
            self.next = self.held.keys().next().copied();
        }
        let mut pictures = Vec::new();
        loop {
            let Some(first) = self.next else { break };
            match self.whole_from(first) {
                Ok(end) => {
                    self.gap_since = None;
                    let mut data = Vec::new();
                    let mut time = 0;
                    let mut damaged = false;
                    for at in first..=end {
                        let Some(packet) = self.held.remove(&at) else { continue };
                        time = packet.time;
                        match self.unpacker.depacketize(&packet.payload) {
                            Ok(bytes) => data.extend_from_slice(&bytes),
                            Err(_) => damaged = true,
                        }
                    }
                    self.next = Some(end + 1);
                    if damaged {
                        self.unpacker = H264Packet::default();
                        self.waiting_for_key = true;
                        ask = true;
                        continue;
                    }
                    match self.finish(time, data) {
                        Some(picture) => pictures.push(picture),
                        None => ask |= self.waiting_for_key,
                    }
                }
                Err(missing) => {
                    // Nothing later has come yet: the picture is simply still arriving.
                    if self.held.range(missing..).next().is_none() {
                        self.gap_since = None;
                        break;
                    }
                    let since = *self.gap_since.get_or_insert(now);
                    if now.duration_since(since) < GAP_WAIT && self.held.len() <= MAX_HELD {
                        break;
                    }
                    // Give the damaged picture up, and every one until a key picture.
                    self.gap_since = None;
                    self.unpacker = H264Packet::default();
                    self.waiting_for_key = true;
                    ask = true;
                    self.lost += 1;
                    match self.held.range(missing..).find(|(_, p)| p.last).map(|(&at, _)| at) {
                        Some(marked) => {
                            self.held.retain(|&at, _| at > marked);
                            self.next = Some(marked + 1);
                        }
                        None => {
                            self.held.clear();
                            self.next = None;
                            self.adrift = true;
                            break;
                        }
                    }
                }
            }
        }
        (pictures, ask)
    }

    /// The last packet of the picture starting at `first`, if all of it is
    /// here; otherwise the first place that is missing.
    fn whole_from(&self, first: u64) -> Result<u64, u64> {
        let time = self.held.get(&first).ok_or(first)?.time;
        let mut at = first;
        loop {
            let packet = self.held.get(&at).ok_or(at)?;
            if packet.time != time {
                // The marked packet never came, but the next picture has begun.
                return Ok(at - 1);
            }
            if packet.last {
                return Ok(at);
            }
            at += 1;
        }
    }

    /// Decides whether a put-together picture can be shown, and makes a key
    /// picture carry its parameter sets.
    fn finish(&mut self, time: u32, data: Vec<u8>) -> Option<Picture> {
        let (mut key, mut has_sps, mut has_pps) = (false, false, false);
        for (kind, unit) in nal_units(&data) {
            match kind {
                5 => key = true,
                7 => {
                    has_sps = true;
                    self.sps = Some(unit.to_vec());
                }
                8 => {
                    has_pps = true;
                    self.pps = Some(unit.to_vec());
                }
                _ => {}
            }
        }
        if data.is_empty() {
            return None;
        }
        if !key {
            return if self.waiting_for_key { None } else { Some(Picture { key, time, data }) };
        }
        let data = if has_sps && has_pps {
            data
        } else {
            let (Some(sps), Some(pps)) = (&self.sps, &self.pps) else { return None };
            [&START[..], sps, &START[..], pps, &data].concat()
        };
        self.waiting_for_key = false;
        Some(Picture { key, time, data })
    }
}

// ── the peer ─────────────────────────────────────────────────────────

/// What the page gets on its media channel: one byte for the kind, one of
/// flags (1: a key picture), eight for the time in microseconds, then the
/// picture or the Opus packet.
pub const VIDEO: u8 = 1;
pub const SOUND: u8 = 2;

/// Where a peer's news and media go: the viewer page (through Tauri channels)
/// or the terminal viewer (`term`).
pub trait Sink: Send + Sync {
    /// What an `RTCPeerConnection` would tell the page: `{"e": "state" | "track" | "open" | "message" | "shut", …}`.
    fn event(&self, event: Value);
    /// A whole picture (`VIDEO`, H.264 Annex B) or an Opus packet (`SOUND`).
    fn media(&self, kind: u8, key: bool, micros: u64, data: &[u8]);
}

/// The viewer page, through the channels it handed `rtc_open`.
struct Page {
    events: Channel<Value>,
    media: Channel<InvokeResponseBody>,
}

impl Sink for Page {
    fn event(&self, event: Value) {
        let _ = self.events.send(event);
    }

    fn media(&self, kind: u8, key: bool, micros: u64, data: &[u8]) {
        let _ = self.media.send(media_message(kind, key, micros, data));
    }
}

fn media_message(kind: u8, key: bool, micros: u64, payload: &[u8]) -> InvokeResponseBody {
    let mut message = Vec::with_capacity(10 + payload.len());
    message.push(kind);
    message.push(u8::from(key));
    message.extend_from_slice(&micros.to_le_bytes());
    message.extend_from_slice(payload);
    InvokeResponseBody::Raw(message)
}

/// Turns RTP times, which start anywhere and wrap, into microseconds from the
/// first one.
struct Clock {
    rate: u64,
    last: Option<u32>,
    ticks: u64,
}

impl Clock {
    fn new(rate: u64) -> Self {
        Clock { rate, last: None, ticks: 0 }
    }

    fn micros(&mut self, time: u32) -> u64 {
        if let Some(last) = self.last {
            self.ticks = self.ticks.saturating_add_signed(i64::from(time.wrapping_sub(last) as i32));
        }
        self.last = Some(time);
        self.ticks * 1_000_000 / self.rate
    }
}

#[derive(Default)]
struct Counters {
    bytes: AtomicU64,
    packets: AtomicU64,
    lost: AtomicU64,
    pictures: AtomicU64,
    key_pictures: AtomicU64,
    /// Between-arrival jitter in 90 kHz ticks, times 16 (RFC 3550).
    jitter: AtomicU64,
    sound_packets: AtomicU64,
}

enum Ask {
    Answer(String, oneshot::Sender<Result<(), String>>),
    Send(String),
    Stats(oneshot::Sender<Value>),
    Close,
}

struct Open {
    ask: mpsc::UnboundedSender<Ask>,
    /// The page's decoder lost its place and needs a key picture.
    key_wanted: Arc<Notify>,
}

fn peers() -> std::sync::MutexGuard<'static, HashMap<u32, Open>> {
    static PEERS: OnceLock<Mutex<HashMap<u32, Open>>> = OnceLock::new();
    PEERS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn runtime() -> Arc<dyn Runtime> {
    static RUNTIME: OnceLock<Arc<dyn Runtime>> = OnceLock::new();
    Arc::clone(RUNTIME.get_or_init(|| default_runtime().expect("tokio runtime feature enabled")))
}

struct Handler {
    sink: Arc<dyn Sink>,
    gathered: mpsc::Sender<()>,
    counters: Arc<Counters>,
    key_wanted: Arc<Notify>,
    closed: Arc<AtomicBool>,
}

fn state_name(state: RTCPeerConnectionState) -> &'static str {
    match state {
        RTCPeerConnectionState::New => "new",
        RTCPeerConnectionState::Connecting => "connecting",
        RTCPeerConnectionState::Connected => "connected",
        RTCPeerConnectionState::Disconnected => "disconnected",
        RTCPeerConnectionState::Failed => "failed",
        RTCPeerConnectionState::Closed => "closed",
        _ => "new",
    }
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    /// A relay address is the one that always works. Once there is one, the
    /// quicker kinds have arrived too, so the offer need not wait for more.
    async fn on_ice_candidate(&self, event: webrtc::peer_connection::RTCPeerConnectionIceEvent) {
        if format!("{:?}", event.candidate.typ) == "Relay" {
            let gathered = self.gathered.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let _ = gathered.try_send(());
            });
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if !self.closed.load(Relaxed) {
            self.sink.event(json!({ "e": "state", "s": state_name(state) }));
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let kind = track.kind().await;
        let Some(&ssrc) = track.ssrcs().await.first() else { return };
        let (sink, counters, closed) = (Arc::clone(&self.sink), Arc::clone(&self.counters), Arc::clone(&self.closed));
        if kind == RtpCodecKind::Audio {
            self.sink.event(json!({ "e": "track", "kind": "audio" }));
            tokio::spawn(async move {
                let mut clock = Clock::new(48_000);
                while let Some(event) = track.poll().await {
                    let TrackRemoteEvent::OnRtpPacket(packet) = event else { continue };
                    if closed.load(Relaxed) {
                        break;
                    }
                    if packet.payload.is_empty() {
                        continue;
                    }
                    counters.sound_packets.fetch_add(1, Relaxed);
                    sink.media(SOUND, false, clock.micros(packet.header.timestamp), &packet.payload);
                }
            });
            return;
        }
        self.sink.event(json!({ "e": "track", "kind": "video" }));
        let key_wanted = Arc::clone(&self.key_wanted);
        tokio::spawn(async move {
            let mut assembler = Assembler::new();
            let mut clock = Clock::new(90_000);
            let mut asked: Option<Instant> = None;
            let mut arrival: Option<(Instant, u32)> = None;
            let mut jitter = 0f64;
            loop {
                let event = tokio::select! {
                    event = track.poll() => event,
                    _ = key_wanted.notified() => {
                        assembler.start_over();
                        asked = Some(Instant::now());
                        let _ = track.write_rtcp(vec![Box::new(PictureLossIndication { sender_ssrc: 0, media_ssrc: ssrc })]).await;
                        continue;
                    }
                };
                let Some(event) = event else { break };
                let TrackRemoteEvent::OnRtpPacket(packet) = event else { continue };
                if closed.load(Relaxed) {
                    break;
                }
                let now = Instant::now();
                counters.packets.fetch_add(1, Relaxed);
                counters.bytes.fetch_add(packet.payload.len() as u64, Relaxed);
                // How unevenly the packets arrive, as RFC 3550 measures it.
                if let Some((then, time)) = arrival {
                    let apart = now.duration_since(then).as_secs_f64() * 90_000.0;
                    let meant = f64::from(packet.header.timestamp.wrapping_sub(time) as i32);
                    jitter += ((apart - meant).abs() - jitter) / 16.0;
                    counters.jitter.store((jitter * 16.0) as u64, Relaxed);
                }
                arrival = Some((now, packet.header.timestamp));
                if packet.payload.is_empty() {
                    continue;
                }
                let (pictures, ask) =
                    assembler.push(now, packet.header.sequence_number, packet.header.timestamp, packet.header.marker, packet.payload);
                counters.lost.store(assembler.lost, Relaxed);
                for picture in pictures {
                    counters.pictures.fetch_add(1, Relaxed);
                    if picture.key {
                        counters.key_pictures.fetch_add(1, Relaxed);
                    }
                    sink.media(VIDEO, picture.key, clock.micros(picture.time), &picture.data);
                }
                // Ask for a key picture, and again if none has come in half a second.
                if ask && asked.is_none_or(|at| now.duration_since(at) > Duration::from_millis(500)) {
                    asked = Some(now);
                    let _ = track.write_rtcp(vec![Box::new(PictureLossIndication { sender_ssrc: 0, media_ssrc: ssrc })]).await;
                }
            }
        });
    }
}

fn video_codec() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90000,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: 102,
        ..Default::default()
    }
}

fn audio_codec() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48000,
            channels: 2,
            sdp_fmtp_line: "minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1".to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: 111,
        ..Default::default()
    }
}

/// This device's address on the network that reaches `peer` (nothing is sent:
/// "connecting" a UDP socket only asks the system which interface it would use).
fn address_towards(peer: std::net::IpAddr) -> Option<std::net::IpAddr> {
    let bind = if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let socket = std::net::UdpSocket::bind(bind).ok()?;
    socket.connect((peer, 9)).ok()?;
    socket.local_addr().ok().map(|a| a.ip()).filter(|ip| !ip.is_unspecified())
}

/// The page's `iceServers` (each `urls` a string or a list of them).
fn ice_servers(given: Option<Value>) -> Vec<RTCIceServer> {
    let Some(Value::Array(servers)) = given else { return Vec::new() };
    servers
        .iter()
        .map(|server| RTCIceServer {
            urls: match &server["urls"] {
                Value::String(one) => vec![one.clone()],
                Value::Array(many) => many.iter().filter_map(|u| u.as_str().map(str::to_string)).collect(),
                _ => Vec::new(),
            },
            username: server["username"].as_str().unwrap_or_default().to_string(),
            credential: server["credential"].as_str().unwrap_or_default().to_string(),
            ..Default::default()
        })
        .filter(|server| !server.urls.is_empty())
        .collect()
}

/// Makes a peer that will receive `host_id`'s video and sound, and returns its
/// offer once its addresses are known. `events` gets what an
/// `RTCPeerConnection` would tell the page; `media` gets the pictures and the
/// sound.
#[tauri::command]
pub async fn rtc_open(
    host_id: String,
    ice_servers: Option<Value>,
    events: Channel<Value>,
    media: Channel<InvokeResponseBody>,
) -> Result<Value, String> {
    open_with(host_id, ice_servers, Arc::new(Page { events, media })).await.map_err(|e| fail(0, format!("{e:#}")))
}

/// Makes a peer that will receive `host_id`'s video and sound into `sink`,
/// and returns `{"id", "offer"}` once its addresses are known. The id is for
/// `rtc_answer`, `rtc_send`, `rtc_key`, `rtc_stats` and `rtc_close`.
pub async fn open_with(host_id: String, servers: Option<Value>, sink: Arc<dyn Sink>) -> anyhow::Result<Value> {
    // The host's own network, or the internet when it is reached through a
    // rendezvous server.
    let direct = crate::session(&host_id).and_then(|(_, address)| {
        address.parse::<std::net::IpAddr>().ok().or_else(|| address.parse::<std::net::SocketAddr>().ok().map(|a| a.ip()))
    });
    let towards = direct.unwrap_or(std::net::IpAddr::from([1, 1, 1, 1]));

    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(video_codec(), RtpCodecKind::Video)?;
    media_engine.register_codec(audio_codec(), RtpCodecKind::Audio)?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;

    let (gathered_tx, mut gathered_rx) = mpsc::channel::<()>(1);
    let counters = Arc::new(Counters::default());
    let key_wanted = Arc::new(Notify::new());
    let closed = Arc::new(AtomicBool::new(false));
    let handler = Arc::new(Handler {
        sink: Arc::clone(&sink),
        gathered: gathered_tx,
        counters: Arc::clone(&counters),
        key_wanted: Arc::clone(&key_wanted),
        closed: Arc::clone(&closed),
    });
    let peer = PeerConnectionBuilder::new()
        .with_configuration(RTCConfigurationBuilder::new().with_ice_servers(ice_servers(servers)).build())
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_handler(handler)
        .with_runtime(runtime())
        .with_udp_addrs(vec![match address_towards(towards) {
            Some(std::net::IpAddr::V4(ip)) => format!("{ip}:0"),
            Some(std::net::IpAddr::V6(ip)) => format!("[{ip}]:0"),
            None => "0.0.0.0:0".to_string(),
        }])
        .build()
        .await?;
    for kind in [RtpCodecKind::Video, RtpCodecKind::Audio] {
        let receive = RTCRtpTransceiverInit { direction: RTCRtpTransceiverDirection::Recvonly, ..Default::default() };
        peer.add_transceiver_from_kind(kind, Some(receive)).await?;
    }
    let channel = peer.create_data_channel("input", None).await?;
    {
        let (channel, sink, closed) = (Arc::clone(&channel), Arc::clone(&sink), Arc::clone(&closed));
        tokio::spawn(async move {
            while let Some(event) = channel.poll().await {
                if closed.load(Relaxed) {
                    break;
                }
                match event {
                    DataChannelEvent::OnOpen => {
                        sink.event(json!({ "e": "open" }));
                    }
                    DataChannelEvent::OnMessage(message) => {
                        sink.event(json!({ "e": "message", "d": String::from_utf8_lossy(&message.data) }));
                    }
                    DataChannelEvent::OnClose => {
                        sink.event(json!({ "e": "shut" }));
                        break;
                    }
                    _ => {}
                }
            }
        });
    }

    let offer = peer.create_offer(None).await?;
    peer.set_local_description(offer).await?;
    let _ = tokio::time::timeout(Duration::from_secs(3), gathered_rx.recv()).await;
    let local = peer.local_description().await.ok_or_else(|| anyhow::anyhow!("no offer was made"))?;
    let offer = serde_json::to_value(&local)?;

    static NEXT: AtomicU32 = AtomicU32::new(1);
    let id = NEXT.fetch_add(1, Relaxed);
    let (ask_tx, mut ask_rx) = mpsc::unbounded_channel::<Ask>();
    peers().insert(id, Open { ask: ask_tx, key_wanted });
    tokio::spawn(async move {
        let started = Instant::now();
        while let Some(ask) = ask_rx.recv().await {
            match ask {
                Ask::Answer(sdp, done) => {
                    let result = match serde_json::from_value::<RTCSessionDescription>(json!({ "type": "answer", "sdp": sdp })) {
                        Ok(answer) => peer.set_remote_description(answer).await.map_err(|e| e.to_string()),
                        Err(e) => Err(e.to_string()),
                    };
                    let _ = done.send(result);
                }
                Ask::Send(text) => {
                    let _ = channel.send_text(&text).await;
                }
                Ask::Stats(done) => {
                    let report = peer.get_stats(Instant::now(), StatsSelector::None).await;
                    let _ = done.send(stats(&report, &counters, started, direct));
                }
                Ask::Close => break,
            }
        }
        closed.store(true, Relaxed);
        let _ = peer.close().await;
    });
    Ok(json!({ "id": id, "offer": offer }))
}

/// What the page's link check and its little figures read, in the shape a
/// browser's `getStats` gives them. What the page counts itself (pictures
/// decoded, their size) it adds itself.
fn stats(report: &rtc::statistics::report::RTCStatsReport, counters: &Counters, started: Instant, direct: Option<std::net::IpAddr>) -> Value {
    let mut out = vec![json!({
        "id": "video",
        "type": "inbound-rtp",
        "kind": "video",
        "bytesReceived": counters.bytes.load(Relaxed),
        "packetsReceived": counters.packets.load(Relaxed),
        "packetsLost": counters.lost.load(Relaxed),
        "jitter": counters.jitter.load(Relaxed) as f64 / 16.0 / 90_000.0,
        "framesReceived": counters.pictures.load(Relaxed),
        "keyFramesDecoded": counters.key_pictures.load(Relaxed),
        "secondsOpen": started.elapsed().as_secs_f64(),
        "soundPackets": counters.sound_packets.load(Relaxed),
    })];
    let mut candidates: HashMap<String, Value> = HashMap::new();
    for entry in report.iter() {
        match entry {
            RTCStatsReportEntry::LocalCandidate(c) | RTCStatsReportEntry::RemoteCandidate(c) => {
                let kind = format!("{:?}", c.candidate_type).to_lowercase();
                let side = if matches!(entry, RTCStatsReportEntry::LocalCandidate(_)) { "local-candidate" } else { "remote-candidate" };
                candidates.insert(
                    entry.id().to_string(),
                    json!({ "id": entry.id(), "type": side, "address": c.address, "port": c.port, "protocol": c.protocol, "candidateType": kind }),
                );
            }
            _ => {}
        }
    }
    // The pair in use: the nominated one that has carried the most.
    let pair = report.candidate_pairs().filter(|p| p.nominated).max_by_key(|p| p.bytes_received + p.bytes_sent);
    if let Some(pair) = pair.or_else(|| report.candidate_pairs().max_by_key(|p| p.bytes_received + p.bytes_sent)) {
        out.push(json!({
            "id": "pair",
            "type": "candidate-pair",
            "nominated": true,
            "state": "succeeded",
            "currentRoundTripTime": pair.current_round_trip_time,
            "localCandidateId": format!("RTCLocalIceCandidate_{}", pair.local_candidate_id),
            "remoteCandidateId": format!("RTCRemoteIceCandidate_{}", pair.remote_candidate_id),
            "bytesReceived": pair.bytes_received,
        }));
        out.push(json!({ "id": "transport", "type": "transport", "selectedCandidatePairId": "pair" }));
        // The library does not always list the far end's address. On the
        // host's own network it is the address the app reached the host at.
        let far = format!("RTCRemoteIceCandidate_{}", pair.remote_candidate_id);
        if let (false, Some(address)) = (candidates.contains_key(&far), direct) {
            candidates.insert(far.clone(), json!({ "id": far, "type": "remote-candidate", "address": address.to_string(), "candidateType": "host" }));
        }
    }
    // Every address either side offered, as a browser lists them; the pair
    // above says which two are in use.
    out.extend(candidates.into_values());
    Value::Array(out)
}

fn ask(id: u32, ask: Ask) -> Result<(), String> {
    match peers().get(&id) {
        Some(open) => open.ask.send(ask).map_err(|_| fail(0, "that connection has ended")),
        None => Err(fail(0, "that connection has ended")),
    }
}

/// The host's answer to the offer.
#[tauri::command]
pub async fn rtc_answer(id: u32, sdp: String) -> Result<(), String> {
    let (done, result) = oneshot::channel();
    ask(id, Ask::Answer(sdp, done))?;
    result.await.map_err(|_| fail(0, "that connection has ended"))?.map_err(|e| fail(0, e))
}

/// A message to the host on the data channel.
#[tauri::command]
pub fn rtc_send(id: u32, text: String) -> Result<(), String> {
    ask(id, Ask::Send(text))
}

/// The page could not decode what it was given: ask the host for a key picture.
#[tauri::command]
pub fn rtc_key(id: u32) {
    if let Some(open) = peers().get(&id) {
        open.key_wanted.notify_one();
    }
}

#[tauri::command]
pub async fn rtc_stats(id: u32) -> Result<Value, String> {
    let (done, result) = oneshot::channel();
    ask(id, Ask::Stats(done))?;
    result.await.map_err(|_| fail(0, "that connection has ended"))
}

#[tauri::command]
pub fn rtc_close(id: u32) {
    if let Some(open) = peers().remove(&id) {
        let _ = open.ask.send(Ask::Close);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A single NAL unit as its own RTP payload.
    fn nal(kind: u8, fill: u8, length: usize) -> Bytes {
        let mut unit = vec![kind];
        unit.extend(std::iter::repeat_n(fill, length));
        Bytes::from(unit)
    }
    const SPS: u8 = 0x67;
    const PPS: u8 = 0x68;
    const IDR: u8 = 0x65;
    const SLICE: u8 = 0x41;

    /// A key picture in three packets (parameter sets, then the picture), at `sequence`.
    fn key_picture(sequence: u16, time: u32) -> Vec<(u16, u32, bool, Bytes)> {
        vec![(sequence, time, false, nal(SPS, 1, 8)), (sequence + 1, time, false, nal(PPS, 2, 4)), (sequence + 2, time, true, nal(IDR, 3, 40))]
    }

    fn feed(assembler: &mut Assembler, now: Instant, packets: &[(u16, u32, bool, Bytes)]) -> (Vec<Picture>, bool) {
        let (mut all, mut asked) = (Vec::new(), false);
        for (sequence, time, last, payload) in packets {
            let (pictures, ask) = assembler.push(now, *sequence, *time, *last, payload.clone());
            all.extend(pictures);
            asked |= ask;
        }
        (all, asked)
    }

    #[test]
    fn a_picture_is_given_as_soon_as_its_last_packet_arrives() {
        let mut assembler = Assembler::new();
        let now = Instant::now();
        let (pictures, _) = feed(&mut assembler, now, &key_picture(100, 9000));
        assert_eq!(pictures.len(), 1, "no waiting for the next picture to begin");
        assert!(pictures[0].key);
        assert_eq!(pictures[0].time, 9000);
        let kinds: Vec<u8> = nal_units(&pictures[0].data).iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds, [7, 8, 5]);
        let (pictures, asked) = feed(&mut assembler, now, &[(103, 12000, true, nal(SLICE, 4, 20))]);
        assert_eq!(pictures.len(), 1);
        assert!(!pictures[0].key && !asked);
    }

    #[test]
    fn packets_out_of_order_are_put_right() {
        let mut assembler = Assembler::new();
        let now = Instant::now();
        feed(&mut assembler, now, &key_picture(10, 0));
        // The second picture's two halves arrive the wrong way round.
        let fragment = |start: bool, end: bool, fill: u8| {
            let mut unit = vec![0x7c, (u8::from(start) << 7) | (u8::from(end) << 6) | 1];
            unit.extend(std::iter::repeat_n(fill, 30));
            Bytes::from(unit)
        };
        let (pictures, _) = feed(&mut assembler, now, &[(14, 3000, true, fragment(false, true, 9))]);
        assert!(pictures.is_empty(), "half a picture is not a picture");
        let (pictures, asked) = feed(&mut assembler, now, &[(13, 3000, false, fragment(true, false, 8))]);
        assert_eq!(pictures.len(), 1);
        assert!(!asked);
        let units = nal_units(&pictures[0].data);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].1.len(), 1 + 60, "both halves, joined into one unit");
        assert!(units[0].1[1..31].iter().all(|&b| b == 8) && units[0].1[31..].iter().all(|&b| b == 9));
    }

    #[test]
    fn a_packet_twice_or_too_late_changes_nothing() {
        let mut assembler = Assembler::new();
        let now = Instant::now();
        let first = key_picture(500, 0);
        feed(&mut assembler, now, &first);
        let (pictures, asked) = feed(&mut assembler, now, &first);
        assert!(pictures.is_empty() && !asked);
        let (pictures, _) = feed(&mut assembler, now, &[(503, 3000, true, nal(SLICE, 1, 10)), (503, 3000, true, nal(SLICE, 1, 10))]);
        assert_eq!(pictures.len(), 1);
    }

    #[test]
    fn a_lost_packet_is_waited_for_then_given_up_until_a_key_picture() {
        let mut assembler = Assembler::new();
        let start = Instant::now();
        feed(&mut assembler, start, &key_picture(0, 0));
        // Packet 3 (a whole picture) never comes; 4 and 5 do.
        let (pictures, asked) = feed(&mut assembler, start, &[(4, 6000, true, nal(SLICE, 1, 10))]);
        assert!(pictures.is_empty() && !asked, "it may yet be sent again");
        let later = start + GAP_WAIT + Duration::from_millis(10);
        let (pictures, asked) = feed(&mut assembler, later, &[(5, 9000, true, nal(SLICE, 2, 10))]);
        assert!(pictures.is_empty(), "pictures that build on the lost one would smear");
        assert!(asked, "a key picture is asked for");
        assert_eq!(assembler.lost, 1);
        let (pictures, asked) = feed(&mut assembler, later, &[(6, 12000, true, nal(SLICE, 3, 10))]);
        assert!(pictures.is_empty() && asked);
        let (pictures, _) = feed(&mut assembler, later, &key_picture(7, 15000));
        assert_eq!(pictures.len(), 1);
        assert!(pictures[0].key);
        let (pictures, asked) = feed(&mut assembler, later, &[(10, 18000, true, nal(SLICE, 4, 10))]);
        assert_eq!(pictures.len(), 1);
        assert!(!asked);
    }

    #[test]
    fn the_lost_packet_arriving_in_time_loses_nothing() {
        let mut assembler = Assembler::new();
        let start = Instant::now();
        feed(&mut assembler, start, &key_picture(0, 0));
        feed(&mut assembler, start, &[(4, 6000, true, nal(SLICE, 2, 10))]);
        let soon = start + Duration::from_millis(40);
        let (pictures, asked) = feed(&mut assembler, soon, &[(3, 3000, true, nal(SLICE, 1, 10))]);
        assert_eq!(pictures.iter().map(|p| p.time).collect::<Vec<_>>(), [3000, 6000], "both, in order");
        assert!(!asked);
        assert_eq!(assembler.lost, 0);
    }

    #[test]
    fn nothing_is_shown_before_the_first_key_picture() {
        let mut assembler = Assembler::new();
        let now = Instant::now();
        let (pictures, asked) = feed(&mut assembler, now, &[(1, 0, true, nal(SLICE, 1, 10))]);
        assert!(pictures.is_empty() && asked);
    }

    #[test]
    fn a_key_picture_without_its_parameter_sets_gets_the_last_ones() {
        let mut assembler = Assembler::new();
        let now = Instant::now();
        feed(&mut assembler, now, &key_picture(0, 0));
        let (pictures, _) = feed(&mut assembler, now, &[(3, 3000, true, nal(IDR, 5, 30))]);
        assert_eq!(pictures.len(), 1);
        let kinds: Vec<u8> = nal_units(&pictures[0].data).iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds, [7, 8, 5]);
    }

    #[test]
    fn sequence_numbers_carry_on_past_their_wrap() {
        let mut assembler = Assembler::new();
        let now = Instant::now();
        feed(&mut assembler, now, &key_picture(65531, 0));
        let (pictures, asked) = feed(
            &mut assembler,
            now,
            &[(65534, 3000, false, nal(SPS, 1, 8)), (65535, 3000, false, nal(PPS, 2, 4)), (0, 3000, true, nal(IDR, 3, 40)), (1, 6000, true, nal(SLICE, 4, 10))],
        );
        assert_eq!(pictures.len(), 2);
        assert!(!asked);
    }

    #[test]
    fn times_run_on_from_the_first_and_past_their_wrap() {
        let mut clock = Clock::new(90_000);
        assert_eq!(clock.micros(u32::MAX - 44_999), 0);
        assert_eq!(clock.micros(45_000), 1_000_000);
        assert_eq!(clock.micros(135_000), 2_000_000);
    }

    #[test]
    fn the_pages_servers_are_read_either_way() {
        let servers = ice_servers(Some(json!([{ "urls": "stun:a.example:3478" }, { "urls": ["turn:b.example:3478"], "username": "u", "credential": "c" }, {}])));
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].urls, ["stun:a.example:3478"]);
        assert_eq!((servers[1].username.as_str(), servers[1].credential.as_str()), ("u", "c"));
    }
}
