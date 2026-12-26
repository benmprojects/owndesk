//! A viewer's session with the phone: a WebRTC peer that sends the phone's
//! screen as H.264 (made on the Android side, see Streamer.kt) and takes the
//! viewer's input on a data channel, passing it to the Accessibility service.
//!
//! It speaks the PC host's protocol (src/session.rs), so the same viewer works:
//! the same signalling, the same data-channel messages, plus a few for the
//! phone ({"t":"nav"}, {"t":"pin"}, {"t":"smooth"} in; {"t":"phone"} out).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use rtc::interceptor::{Attribute, Interceptor, Packet, Slot, StreamInfo, TaggedPacket};
use rtc::media::Sample;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS};
use rtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtc::sansio::Protocol;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::MediaStreamTrack;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_local::{TrackLocal, TrackLocalEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceServer,
    RTCIceGatheringState, RTCPeerConnectionState, RTCSessionDescription, Registry, register_default_interceptors,
};
use webrtc::runtime::{Runtime, default_runtime};

use super::audit::{self, Event};
use super::bridge;

fn runtime() -> Arc<dyn Runtime> {
    static RUNTIME: OnceLock<Arc<dyn Runtime>> = OnceLock::new();
    Arc::clone(RUNTIME.get_or_init(|| default_runtime().expect("tokio runtime feature enabled")))
}

/// Lets the viewer's keyframe requests (PLI and FIR) through to this program
/// (as in the PC host's session.rs).
#[derive(Default)]
struct KeyframeRequestForwarder {
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for KeyframeRequestForwarder {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = rtc::shared::error::Error;
    type Time = Instant;

    fn handle_read(&mut self, mut msg: TaggedPacket) -> Result<(), Self::Error> {
        if let Packet::Rtcp(packets) = &msg.message.packet {
            let requests: Vec<Box<dyn rtc::rtcp::Packet>> = packets
                .iter()
                .filter(|packet| {
                    let payload = packet.as_any();
                    payload.is::<PictureLossIndication>() || payload.is::<FullIntraRequest>()
                })
                .cloned()
                .collect();
            if requests.is_empty() {
                return Ok(());
            }
            msg.message.packet = Packet::Rtcp(requests);
            msg.message.add(Attribute::DeliverToApplication);
        }
        self.read_queue.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write_queue.pop_front()
    }
}

impl Interceptor for KeyframeRequestForwarder {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

/// Who a session belongs to.
pub struct Owner {
    pub device_id: String,
    pub name: String,
    /// False for a view-only device: its input is dropped.
    pub control: bool,
    /// The device was let in without anyone being asked.
    pub unattended: bool,
    /// What the device signed in with: the session is refused if that stops
    /// counting while it is being set up.
    pub pass: super::auth::Pass,
}

/// Thrown by `create` when the device was signed out while its session was
/// being set up (the host was turned off, or the device removed).
#[derive(Debug)]
pub struct SignedOut;

impl std::fmt::Display for SignedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sign in first")
    }
}

impl std::error::Error for SignedOut {}

/// Ends a session; carries the reason shown to the viewer.
type Done = mpsc::Sender<&'static str>;

struct Active {
    done: Done,
    device_id: String,
    control: bool,
    unattended: bool,
    /// The viewer is connected.
    connected: Arc<std::sync::atomic::AtomicBool>,
}

/// The sessions streaming now: one device at a time, one session each.
static ACTIVE: Mutex<Vec<Active>> = Mutex::new(Vec::new());

fn active() -> std::sync::MutexGuard<'static, Vec<Active>> {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn any_active() -> bool {
    !active().is_empty()
}

/// Every session streaming now, or on its way.
pub fn open_sessions() -> Vec<super::auth::Open> {
    active()
        .iter()
        .map(|a| super::auth::Open {
            device_id: a.device_id.clone(),
            control: a.control,
            unattended: a.unattended,
            connected: a.connected.load(std::sync::atomic::Ordering::SeqCst),
        })
        .collect()
}

/// Why a session ended when the viewer said goodbye.
const VIEWER_LEFT: &str = "The viewer disconnected.";

fn end_where(which: impl Fn(&Active) -> bool, why: &'static str) {
    active().retain(|a| {
        if which(a) {
            let _ = a.done.try_send(why);
            false
        } else {
            true
        }
    });
}

/// Ends every session of one device (it was removed or changed).
pub fn end_device(device_id: &str, why: &'static str) {
    end_where(|a| a.device_id == device_id, why);
}

/// Ends every session (the host was turned off).
pub fn end_all() {
    end_where(|_| true, super::named!("This ", " stopped letting devices connect."));
}

struct Handler {
    control: bool,
    gathered: mpsc::Sender<()>,
    connected: mpsc::Sender<()>,
    done: Done,
    channel: Arc<Mutex<Option<Arc<dyn DataChannel>>>>,
    /// Counts connection-state changes, so a pause that has since ended is
    /// not acted on.
    changes: Arc<std::sync::atomic::AtomicU64>,
}

/// How long a paused connection may take to carry on before the session ends.
/// Across the internet a pause of a few seconds is ordinary.
const PAUSE_ALLOWED: Duration = Duration::from_secs(20);

/// Viewer messages the phone acts on (when the device may control it).
const CONTROL: &[&str] = &["md", "mm", "mu", "wh", "kd", "ku", "tx", "nav", "pin"];

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    /// A relay address is the one that always works. Once there is one, the
    /// quicker kinds have arrived too, so the answer need not wait for every
    /// remaining address on every network adapter.
    async fn on_ice_candidate(&self, event: webrtc::peer_connection::RTCPeerConnectionIceEvent) {
        if format!("{:?}", event.candidate.typ) == "Relay" {
            let gathered = self.gathered.clone();
            runtime().spawn(Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = gathered.try_send(());
            }));
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        use std::sync::atomic::Ordering::SeqCst;
        let change = self.changes.fetch_add(1, SeqCst) + 1;
        match state {
            RTCPeerConnectionState::Connected => {
                let _ = self.connected.try_send(());
            }
            RTCPeerConnectionState::Disconnected => {
                // Paused, not over. End only if it stays that way.
                let (changes, done) = (Arc::clone(&self.changes), self.done.clone());
                runtime().spawn(Box::pin(async move {
                    tokio::time::sleep(PAUSE_ALLOWED).await;
                    if changes.load(SeqCst) == change {
                        let _ = done.try_send(super::named!("The connection to the ", " was lost."));
                    }
                }));
            }
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                let _ = self.done.try_send(super::named!("The connection to the ", " ended."));
            }
            _ => {}
        }
    }

    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        *self.channel.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&channel));
        let control = self.control;
        let done = self.done.clone();
        runtime().spawn(Box::pin(async move {
            // The channel is usually open already when it arrives.
            let _ = channel.send_text(&bridge::state().to_string()).await;
            while let Some(event) = channel.poll().await {
                match event {
                    DataChannelEvent::OnMessage(message) => {
                        let Ok(value) = serde_json::from_slice::<Value>(&message.data) else { continue };
                        let kind = value["t"].as_str().unwrap_or("");
                        match kind {
                            "bye" => {
                                let _ = done.try_send(VIEWER_LEFT);
                                break;
                            }
                            // Listening is part of viewing, so a view-only device may.
                            "sound" => bridge::send(&json!({ "op": "sound", "on": value["on"].as_bool().unwrap_or(false) })),
                            // The viewer asks what the phone can show (when its channel opens).
                            "state" => {
                                let _ = channel.send_text(&bridge::state().to_string()).await;
                                bridge::send(&json!({ "op": "state" }));
                            }
                            "smooth" if control => bridge::send(&json!({ "op": "smooth" })),
                            // Black-screen mode: cover the phone's own screen while it is controlled.
                            "blackout" if control => bridge::send(&json!({ "op": "blackout", "on": value["on"].as_bool().unwrap_or(false) })),
                            "wake" if control => bridge::send(&json!({ "op": "wake", "unlock": value["unlock"].as_bool().unwrap_or(false) })),
                            // "Lock when I disconnect": the phone locks when this session ends.
                            "lockend" if control => bridge::send(&json!({ "op": "lockend", "on": value["on"].as_bool().unwrap_or(false) })),
                            // Input goes to the Accessibility service as it came.
                            // (A PIN key is passed straight on and never kept.)
                            k if control && CONTROL.contains(&k) => bridge::send(&json!({ "op": "input", "e": value })),
                            _ => {}
                        }
                    }
                    // Tell the viewer straight away what the phone can show.
                    DataChannelEvent::OnOpen => {
                        let _ = channel.send_text(&bridge::state().to_string()).await;
                    }
                    DataChannelEvent::OnClose => break,
                    _ => {}
                }
            }
        }));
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

/// This phone's address on the network that reaches `peer` (nothing is sent:
/// "connecting" a UDP socket only asks the system which interface it would use).
fn address_towards(peer: std::net::IpAddr) -> Option<std::net::IpAddr> {
    let bind = if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let socket = std::net::UdpSocket::bind(bind).ok()?;
    socket.connect((peer, 9)).ok()?;
    socket.local_addr().ok().map(|a| a.ip()).filter(|ip| !ip.is_unspecified())
}

/// Answers a viewer's WebRTC offer and streams the phone's screen once connected.
/// `peer` is the viewer's address: video is offered only on the network that
/// reaches it. (A phone has several at once, Wi-Fi, a VPN and mobile data, and
/// answering on another one than the viewer chose stalls the connection.)
///
/// `ice` is set for a viewer that came through the rendezvous server: the STUN
/// and TURN servers that find a path across the internet. Video is then
/// offered on the phone's main internet connection.
pub async fn create(
    offer: RTCSessionDescription,
    owner: Owner,
    peer: std::net::IpAddr,
    ice: Option<Vec<super::rendezvous::IceServer>>,
) -> Result<RTCSessionDescription> {
    let towards = if ice.is_some() { std::net::IpAddr::from([1, 1, 1, 1]) } else { peer };
    let servers: Vec<RTCIceServer> = ice
        .unwrap_or_default()
        .into_iter()
        .map(|s| RTCIceServer { urls: s.urls, username: s.username, credential: s.credential, ..Default::default() })
        .collect();
    let video = video_codec();
    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(video.clone(), RtpCodecKind::Video)?;
    media_engine.register_codec(audio_codec(), RtpCodecKind::Audio)?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
    let registry = registry.with(Slot::from(14_000), KeyframeRequestForwarder::default());

    let (gathered_tx, mut gathered_rx) = mpsc::channel::<()>(1);
    let (connected_tx, mut connected_rx) = mpsc::channel::<()>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<&'static str>(4);
    let channel: Arc<Mutex<Option<Arc<dyn DataChannel>>>> = Default::default();
    let handler = Arc::new(Handler {
        control: owner.control,
        gathered: gathered_tx,
        connected: connected_tx,
        done: done_tx.clone(),
        channel: Arc::clone(&channel),
        changes: Default::default(),
    });

    let peer = PeerConnectionBuilder::new()
        .with_configuration(RTCConfigurationBuilder::new().with_ice_servers(servers).build())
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

    let ssrc = rand::random::<u32>();
    let track = Arc::new(TrackLocalStaticSample::new(
        Instant::now(),
        MediaStreamTrack::new(
            "owndesk".to_string(),
            "owndesk-video".to_string(),
            "owndesk-video".to_string(),
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(ssrc), ..Default::default() },
                codec: video.rtp_codec.clone(),
                ..Default::default()
            }],
        ),
    )?);
    let sender = peer.add_track(Arc::clone(&track) as Arc<dyn TrackLocal>).await?;

    // The phone's sound, sent while the viewer has it on (smooth video only).
    let audio_ssrc = rand::random::<u32>();
    let audio_track = Arc::new(TrackLocalStaticSample::new(
        Instant::now(),
        MediaStreamTrack::new(
            "owndesk-audio".to_string(),
            "owndesk-audio".to_string(),
            "owndesk-audio".to_string(),
            RtpCodecKind::Audio,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(audio_ssrc), ..Default::default() },
                codec: audio_codec().rtp_codec.clone(),
                ..Default::default()
            }],
        ),
    )?);
    let audio_sender = peer.add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal>).await?;

    peer.set_remote_description(offer).await?;
    let answer = peer.create_answer(None).await?;
    peer.set_local_description(answer).await?;
    let _ = tokio::time::timeout(Duration::from_secs(5), gathered_rx.recv()).await;
    let local = peer.local_description().await.ok_or_else(|| anyhow!("no local description was generated"))?;

    // One device at a time; the same device opening it again replaces its
    // earlier session.
    let connected: Arc<std::sync::atomic::AtomicBool> = Default::default();
    if owner.pass.still_good() {
        end_where(|_| true, super::named!("Another device connected to this ", "."));
    }
    // Looked at with the list held: whatever signs the device out does that
    // first and ends its sessions second, so this one is either refused here or
    // ended there.
    let refused = {
        let mut active = active();
        let refused = !owner.pass.still_good();
        if !refused {
            active.push(Active {
                done: done_tx.clone(),
                device_id: owner.device_id.clone(),
                control: owner.control,
                unattended: owner.unattended,
                connected: Arc::clone(&connected),
            });
        }
        refused
    };
    if refused {
        let _ = peer.close().await;
        return Err(SignedOut.into());
    }

    tokio::spawn(async move {
        let mine = done_tx.clone();
        let mut why = "The session ended.";
        let outcome = async {
            tokio::select! {
                _ = connected_rx.recv() => {}
                reason = done_rx.recv() => {
                    why = reason.unwrap_or(why);
                    return Ok(());
                }
                _ = tokio::time::sleep(Duration::from_secs(30)) => {
                    return Err(anyhow!("viewer did not connect within 30 seconds"));
                }
            }
            connected.store(true, std::sync::atomic::Ordering::SeqCst);
            audit::record(
                Event::SessionStarted,
                &format!("\"{}\" ({}) is {} this {}", owner.name, owner.device_id, if owner.control { "controlling" } else { "viewing" }, super::WHAT),
            );
            let payload_type = sender
                .get_parameters()
                .await?
                .rtp_parameters
                .codecs
                .first()
                .map(|codec| codec.payload_type)
                .ok_or_else(|| anyhow!("the viewer's browser did not accept H.264"))?;

            let audio_payload = audio_sender
                .get_parameters()
                .await
                .ok()
                .and_then(|p| p.rtp_parameters.codecs.first().map(|c| c.payload_type));
            let mut frames = bridge::frames();
            let mut sound = bridge::sound();
            let mut events = bridge::events();
            let mut sound_on = false;
            bridge::send(&json!({ "op": "start" }));
            bridge::send(&json!({ "op": "keyframe" }));
            bridge::send(&json!({ "op": "state" }));

            // The viewer's keyframe requests go to the phone's encoder.
            let feedback = Arc::clone(&track);
            let feedback_task = tokio::spawn(async move {
                while let Some(TrackLocalEvent::OnRtcpPacket(_)) = feedback.poll().await {
                    bridge::send(&json!({ "op": "keyframe" }));
                }
            });

            let say = |message: Value| {
                let open = channel.lock().unwrap_or_else(|e| e.into_inner()).clone();
                async move {
                    if let Some(open) = open {
                        let _ = open.send_text(&message.to_string()).await;
                    }
                }
            };
            say(bridge::state()).await;

            let mut info_tick = tokio::time::interval(Duration::from_secs(5));
            let (mut frames_sent, mut counted_since) = (0u32, Instant::now());
            let mut last_pts: Option<u64> = None;
            let result = loop {
                tokio::select! {
                    reason = done_rx.recv() => {
                        why = reason.unwrap_or(why);
                        break Ok(());
                    }
                    event = events.recv() => {
                        let Ok(event) = event else { continue };
                        match event["t"].as_str() {
                            // Sound started or stopped on the phone: tell the viewer as the PC does.
                            Some("audio") => {
                                sound_on = event["on"] == true;
                                let mut notice = json!({ "t": "sound", "on": sound_on });
                                if let Some(why) = event["why"].as_str() {
                                    notice["why"] = json!(why);
                                }
                                say(notice).await;
                            }
                            Some("saved") => {}
                            _ => say(event).await,
                        }
                    }
                    packet = sound.recv() => {
                        let (Ok(packet), Some(payload_type)) = (packet, audio_payload) else { continue };
                        let sample = Sample { data: packet, duration: Duration::from_millis(20), ..Sample::new(Instant::now()) };
                        let _ = audio_track.sample_writer(audio_ssrc, payload_type).write_sample(&sample).await;
                    }
                    _ = info_tick.tick() => {
                        let seconds = counted_since.elapsed().as_secs_f64().max(0.5);
                        let state = bridge::state();
                        let smooth = state["mode"] == "smooth";
                        let notice = json!({
                            "t": "info",
                            "encoder": if cfg!(target_os = "linux") { "OpenH264 (processor)" } else { "the phone's hardware encoder" },
                            "sent_fps": (f64::from(frames_sent) / seconds * 10.0).round() / 10.0,
                            "target_fps": if smooth || cfg!(target_os = "linux") { 30 } else { 1 },
                            "target_kbps": 6000,
                            "sound": sound_on,
                            "phone": state["mode"],
                            "bridge": bridge::status(),
                        });
                        (frames_sent, counted_since) = (0, Instant::now());
                        say(notice).await;
                        // And the phone's state again, in case the viewer missed it.
                        say(state).await;
                    }
                    frame = frames.recv() => {
                        let frame = match frame {
                            Ok(frame) => frame,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                bridge::send(&json!({ "op": "keyframe" }));
                                continue;
                            }
                            Err(_) => break Ok(()),
                        };
                        let duration = match last_pts {
                            Some(last) if frame.pts_us > last => Duration::from_micros((frame.pts_us - last).min(2_000_000)),
                            _ => Duration::from_millis(33),
                        };
                        last_pts = Some(frame.pts_us);
                        let sample = Sample { data: frame.data.clone(), duration, ..Sample::new(Instant::now()) };
                        frames_sent += 1;
                        let _ = track.sample_writer(ssrc, payload_type).write_sample(&sample).await;
                    }
                }
            };
            feedback_task.abort();
            result
        }
        .await;
        if let Err(e) = outcome {
            eprintln!("session ended: {e:#}");
        }
        audit::record(Event::SessionEnded, &format!("\"{}\" ({})", owner.name, owner.device_id));
        active().retain(|a| !a.done.same_channel(&mine));
        if !any_active() {
            bridge::send(&json!({ "op": "sound", "on": false }));
            bridge::send(&json!({ "op": "stop" }));
        }
        let open = channel.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(open) = open {
            let notice = json!({ "t": "end", "why": why }).to_string();
            // A viewer that doesn't hear this takes it for a lost connection
            // and opens the session again, so wait for its goodbye.
            if open.send_text(&notice).await.is_ok() && why != VIEWER_LEFT {
                let heard = async { while done_rx.recv().await.is_some_and(|reason| reason != VIEWER_LEFT) {} };
                let _ = tokio::time::timeout(Duration::from_secs(2), heard).await;
            }
        }
        let _ = peer.close().await;
    });
    Ok(local)
}
