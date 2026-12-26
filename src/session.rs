//! One viewer connection: a WebRTC peer that sends the window as H.264 video
//! and receives input events on a data channel.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use rtc::interceptor::{Attribute, Interceptor, Packet, Slot, StreamInfo, TaggedPacket};
use rtc::media::Sample;
use rtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::sansio::Protocol;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS};
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use tokio::sync::mpsc;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::MediaStreamTrack;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_local::{TrackLocal, TrackLocalEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceGatheringState, RTCIceServer, RTCPeerConnectionState, RTCSessionDescription,
    Registry, register_default_interceptors,
};
use webrtc::runtime::{Runtime, default_runtime};

use crate::quality::Quality;
use crate::{audio, capture, desktop, input};

/// How long a change of picture quality waits for the old capture and encoder
/// to let go before the new ones start.
const RESTART_WAIT: Duration = Duration::from_secs(2);

/// What a session streams and sends input to.
#[derive(Clone, Copy)]
pub enum Source {
    /// A single application window, by handle.
    Window(usize),
    /// One monitor or all of them (keeps working when the PC is locked).
    Desktop(desktop::Screen),
}

impl Source {
    fn describe(&self) -> String {
        match self {
            Source::Window(hwnd) => format!("window {hwnd:#x}"),
            Source::Desktop(screen) => format!("the desktop ({screen:?})"),
        }
    }
}

fn runtime() -> Arc<dyn Runtime> {
    static RUNTIME: OnceLock<Arc<dyn Runtime>> = OnceLock::new();
    Arc::clone(RUNTIME.get_or_init(|| default_runtime().expect("tokio runtime feature enabled")))
}

/// Lets the viewer's keyframe requests (PLI and FIR) through to this program.
///
/// Incoming RTCP normally stops inside the WebRTC stack, which answers things
/// like retransmission requests itself. A keyframe request is the one kind
/// only the encoder can answer, so this marks those for delivery to the app.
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
#[derive(Clone)]
pub struct Owner {
    /// The paired device's id. In the window helper it is passed on by the
    /// LocalSystem helper, which has already checked the device.
    pub device_id: String,
    pub name: String,
    /// False for a view-only device: its input is dropped.
    pub control: bool,
    /// False in the window helper: the LocalSystem helper writes the audit
    /// record for sessions it hands over.
    pub audit: bool,
    /// The device was let in without anyone being asked.
    pub unattended: bool,
    /// What the device signed in with: the session is refused if that stops
    /// counting while it is being set up. None in the window helper: the
    /// LocalSystem helper checks.
    pub pass: Option<crate::auth::Pass>,
}

impl Source {
    /// What makes two sessions "the same": opening the same window or screen
    /// again replaces the earlier session instead of adding another.
    fn key(&self) -> String {
        match self {
            Source::Window(hwnd) => format!("window:{hwnd}"),
            Source::Desktop(screen) => format!("screen:{screen:?}"),
        }
    }
}

/// How many windows and screens one device may stream at once.
pub const MAX_SESSIONS_PER_DEVICE: usize = 6;

/// One session that is streaming (or about to).
struct Active {
    done: Done,
    device_id: String,
    source: String,
    /// When the viewer last sent anything (`now_ms`), for an app window: the
    /// one in use is the one an administrator prompt is shown through.
    used: Option<Arc<AtomicU64>>,
    control: bool,
    unattended: bool,
    /// The viewer is connected, and the session bar is up.
    connected: Arc<AtomicBool>,
}

/// Milliseconds since this program started.
fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// True when `used` belongs to the app window its device used last.
fn used_last(device_id: &str, used: &Arc<AtomicU64>) -> bool {
    let active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    let mine = used.load(Ordering::Relaxed);
    !active.iter().any(|a| {
        a.device_id == device_id
            && a.used.as_ref().is_some_and(|other| !Arc::ptr_eq(other, used) && other.load(Ordering::Relaxed) > mine)
    })
}

/// Every session streaming now. One device at a time may connect, and it may
/// open several windows (each its own session); a new device ends the
/// sessions of any other.
static ACTIVE: Mutex<Vec<Active>> = Mutex::new(Vec::new());

/// Ends a session; carries the reason shown to the viewer.
pub type Done = mpsc::Sender<&'static str>;

/// A session that ended: device id, what it showed (`Source::key`), and why.
pub type Ended = (String, String, &'static str);

/// Every session's end, as it happens. The window helper passes these on to
/// the LocalSystem helper, which writes the audit record for the app-window
/// sessions it handed over.
fn ended_sender() -> &'static tokio::sync::broadcast::Sender<Ended> {
    static ENDED: OnceLock<tokio::sync::broadcast::Sender<Ended>> = OnceLock::new();
    ENDED.get_or_init(|| tokio::sync::broadcast::channel(32).0)
}

/// Waits until the session of `device_id` showing window `hwnd` ends, and
/// says why; at once if there is none.
pub async fn window_session_ended(device_id: &str, hwnd: usize) -> &'static str {
    let mut ends = ended_sender().subscribe();
    let key = Source::Window(hwnd).key();
    let open = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|a| a.device_id == device_id && a.source == key);
    if !open {
        return "The session had already ended.";
    }
    loop {
        match ends.recv().await {
            Ok((device, source, why)) if device == device_id && source == key => return why,
            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return "The session ended.",
        }
    }
}

/// Told to the viewer when the person at the PC clicks Disconnect.
pub const DISCONNECTED: &str = "The person at the PC ended the session.";

/// Every session streaming now, or on its way.
pub fn open_sessions() -> Vec<crate::auth::Open> {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|a| crate::auth::Open {
            device_id: a.device_id.clone(),
            control: a.control,
            unattended: a.unattended,
            connected: a.connected.load(Ordering::SeqCst),
        })
        .collect()
}

/// Ends the sessions that `which` picks, telling each viewer `why`.
fn end_where(which: impl Fn(&Active) -> bool, why: &'static str) {
    let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    active.retain(|a| {
        if which(a) {
            let _ = a.done.try_send(why);
            false
        } else {
            true
        }
    });
}

/// Ends every session of one device.
pub fn end_device(device_id: &str, why: &'static str) {
    end_where(|a| a.device_id == device_id, why);
}

/// Ends the sessions of every device except `device_id`.
pub fn end_others(device_id: &str, why: &'static str) {
    end_where(|a| a.device_id != device_id, why);
}

/// Ends every session.
pub fn end_all(why: &'static str) {
    end_where(|_| true, why);
}

/// Thrown by `create` when a device already has the most sessions allowed.
#[derive(Debug)]
pub struct TooMany;

impl std::fmt::Display for TooMany {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "This device already has {MAX_SESSIONS_PER_DEVICE} windows open on this PC. Close one first.")
    }
}

impl std::error::Error for TooMany {}

/// Thrown by `create` when the device was signed out while its session was
/// being set up (Disconnect, or it was removed).
#[derive(Debug)]
pub struct SignedOut;

impl std::fmt::Display for SignedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sign in first")
    }
}

impl std::error::Error for SignedOut {}

/// The session bars on show, one per device however many of its windows are
/// open, with how many sessions are using each.
static BARS: Mutex<Vec<(String, usize, Option<Box<dyn Send>>)>> = Mutex::new(Vec::new());

/// Keeps a device's session bar up while held; the last one dropped hides it.
struct BarHold(String);

fn hold_bar(owner: &Owner) -> BarHold {
    let mut bars = BARS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = bars.iter_mut().find(|(id, ..)| *id == owner.device_id) {
        entry.1 += 1;
    } else {
        // The person at the PC sees who is connected, and can cut them off:
        // Disconnect ends every session of that device.
        let device = owner.device_id.clone();
        let bar = crate::show_session_bar(
            owner,
            Box::new(move || crate::person_disconnected(&device)),
        );
        bars.push((owner.device_id.clone(), 1, bar));
    }
    BarHold(owner.device_id.clone())
}

impl Drop for BarHold {
    fn drop(&mut self) {
        let finished = {
            let mut bars = BARS.lock().unwrap_or_else(|e| e.into_inner());
            let Some(at) = bars.iter().position(|(id, ..)| *id == self.0) else { return };
            bars[at].1 -= 1;
            (bars[at].1 == 0).then(|| bars.remove(at))
        };
        drop(finished); // hides the bar, outside the lock
    }
}

/// The title of a window, for keeping the viewer's window title up to date.
fn window_title(hwnd: usize) -> String {
    use windows::Win32::UI::WindowsAndMessaging::GetWindowTextW;
    let mut buffer = [0u16; 512];
    let hwnd = windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void);
    let len = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

struct Handler {
    control: bool,
    /// Where input goes; emptied when the session ends, which stops the input
    /// thread (and puts back a window that was fitted to a phone).
    input: InputSlot,
    gathered: mpsc::Sender<()>,
    connected: mpsc::Sender<()>,
    done: Done,
    /// The viewer's data channel, so the end of the session can be announced.
    channel: Arc<Mutex<Option<Arc<dyn DataChannel>>>>,
    /// The viewer turned sound on or off.
    sound: mpsc::Sender<bool>,
    /// The viewer picked another picture quality.
    quality: mpsc::Sender<Quality>,
    /// The viewer went out of sight (its app in the background, its screen
    /// off, its window minimised) or came back.
    hidden: mpsc::Sender<bool>,
    /// Counts connection-state changes, so a pause that has since ended is
    /// not acted on.
    changes: Arc<std::sync::atomic::AtomicU64>,
    /// Whose session this is, when it crosses networks (for the log).
    away: Option<String>,
    started: Instant,
    /// The viewer asked for the PC to be locked when this session ends.
    lock_on_end: Arc<std::sync::atomic::AtomicBool>,
    /// A whole screen is shown, not one app (Ctrl+Alt+Del is for these).
    desktop: bool,
    /// Privacy mode, for a device that controls a whole screen.
    privacy: Option<Arc<crate::privacy::Privacy>>,
    /// When the viewer last sent anything (`now_ms`).
    used: Arc<AtomicU64>,
}

/// How long a viewer may stay out of sight (its app in the background, its
/// screen off) before the session ends, unless it is playing the sound. No
/// picture is sent meanwhile; ending it also frees the connection, which on a
/// phone keeps waking the radio. The viewer opens it again when it is back.
const HIDDEN_ALLOWED: Duration = Duration::from_secs(120);

/// Why a session ended when the viewer said goodbye.
const VIEWER_LEFT: &str = "The viewer disconnected.";

/// Told to the viewer when a session ends for that reason, so it knows to open
/// it again when it is back in sight.
const ENDED_HIDDEN: &str = "Closed after two minutes in the background.";

/// How long a paused connection may take to carry on before the session ends.
/// Across the internet a pause of a few seconds is ordinary: a phone moving
/// between cells, a relay hiccup, the two ends settling on a better path.
const PAUSE_ALLOWED: Duration = Duration::from_secs(20);

impl Handler {
    fn note(&self, what: &str) {
        if let Some(name) = &self.away {
            let at = self.started.elapsed().as_secs_f32();
            crate::audit::record(crate::audit::Event::Link, &format!("video path for \"{name}\": {what} {at:.0} s in"));
        }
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
        println!("viewer connection: {state}");
        let change = self.changes.fetch_add(1, Ordering::SeqCst) + 1;
        match state {
            RTCPeerConnectionState::Connected => {
                if self.connected.try_send(()).is_err() {
                    // Not the first time: it had paused and has carried on.
                    self.note("carried on");
                }
            }
            RTCPeerConnectionState::Disconnected => {
                // Paused, not over. End only if it stays that way.
                self.note("paused");
                let (changes, done) = (Arc::clone(&self.changes), self.done.clone());
                runtime().spawn(Box::pin(async move {
                    tokio::time::sleep(PAUSE_ALLOWED).await;
                    if changes.load(Ordering::SeqCst) == change {
                        let _ = done.try_send("The connection to the host was lost.");
                    }
                }));
            }
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                self.note(if state == RTCPeerConnectionState::Failed { "failed" } else { "closed" });
                let _ = self.done.try_send("The connection to the host ended.");
            }
            _ => {}
        }
    }

    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        *self.channel.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&channel));
        let input = Arc::clone(&self.input);
        let control = self.control;
        let done = self.done.clone();
        let sound = self.sound.clone();
        let quality = self.quality.clone();
        let hidden = self.hidden.clone();
        let lock_on_end = Arc::clone(&self.lock_on_end);
        let desktop = self.desktop;
        let privacy = self.privacy.clone();
        let used = Arc::clone(&self.used);
        runtime().spawn(Box::pin(async move {
            while let Some(event) = channel.poll().await {
                match event {
                    DataChannelEvent::OnMessage(message) => {
                        used.store(now_ms(), Ordering::Relaxed);
                        if std::env::var_os("OWNDESK_LOG_INPUT").is_some() {
                            // The kind of message only, never what it holds:
                            // these carry live keystrokes, passwords included.
                            let kind = serde_json::from_slice::<serde_json::Value>(&message.data)
                                .ok()
                                .and_then(|value| value["t"].as_str().map(str::to_string))
                                .unwrap_or_else(|| "?".into());
                            eprintln!("input: {kind} ({} bytes)", message.data.len());
                        }
                        // The viewer is leaving: end now rather than waiting
                        // to notice the connection has gone.
                        if message.data.starts_with(br#"{"t":"bye""#) {
                            let _ = done.try_send(VIEWER_LEFT);
                            break;
                        }
                        // Sound on or off (listening is part of viewing, so
                        // a view-only device may too).
                        if message.data.starts_with(br#"{"t":"sound""#) {
                            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&message.data) {
                                let _ = sound.try_send(value["on"].as_bool().unwrap_or(false));
                            }
                            continue;
                        }
                        // Picture quality (part of viewing too). A name this
                        // host doesn't know is left unanswered.
                        if message.data.starts_with(br#"{"t":"quality""#) {
                            let wanted = serde_json::from_slice::<serde_json::Value>(&message.data)
                                .ok()
                                .and_then(|value| value["q"].as_str().and_then(Quality::from_name));
                            if let Some(wanted) = wanted {
                                let _ = quality.try_send(wanted);
                            }
                            continue;
                        }
                        // Out of sight, or back: no picture is sent while
                        // nobody can see it (part of viewing too).
                        if message.data.starts_with(br#"{"t":"hidden""#) {
                            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&message.data) {
                                let _ = hidden.try_send(value["on"].as_bool().unwrap_or(false));
                            }
                            continue;
                        }
                        if !control {
                            continue; // view-only device
                        }
                        // What keys can't do: lock the PC (now, or when this
                        // session ends) and Ctrl+Alt+Del.
                        if message.data.starts_with(br#"{"t":"lockend""#) {
                            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&message.data) {
                                lock_on_end.store(value["on"].as_bool().unwrap_or(false), std::sync::atomic::Ordering::Relaxed);
                            }
                            continue;
                        }
                        // Privacy mode: cover the PC's own screens and
                        // block its keyboard and mouse.
                        if message.data.starts_with(br#"{"t":"privacy""#) {
                            let on = serde_json::from_slice::<serde_json::Value>(&message.data)
                                .map(|value| value["on"].as_bool().unwrap_or(false))
                                .unwrap_or(false);
                            match &privacy {
                                Some(privacy) => privacy.set(on),
                                None => {
                                    let notice = serde_json::json!({ "t": "privacy", "on": false, "why": "Privacy mode is for a whole screen, not a single app." }).to_string();
                                    let _ = channel.send_text(&notice).await;
                                }
                            }
                            continue;
                        }
                        let asked = if message.data.starts_with(br#"{"t":"lock""#) {
                            // The viewer's own doing, not someone at the PC.
                            if let Some(privacy) = &privacy {
                                privacy.viewer_leaving();
                            }
                            Some(if crate::keys::lock() { Ok(()) } else { Err("The PC couldn't be locked.") })
                        } else if message.data.starts_with(br#"{"t":"cad""#) {
                            if let Some(privacy) = &privacy {
                                privacy.viewer_leaving();
                            }
                            Some(if desktop {
                                crate::keys::ctrl_alt_del()
                            } else {
                                Err("Ctrl+Alt+Del is for a whole screen, not a single app.")
                            })
                        } else {
                            None
                        };
                        if let Some(answer) = asked {
                            if let Err(why) = answer {
                                let notice = serde_json::json!({ "t": "notice", "s": why }).to_string();
                                let _ = channel.send_text(&notice).await;
                            }
                            continue;
                        }
                        match serde_json::from_slice::<input::InputEvent>(&message.data) {
                            Ok(event) => {
                                if let Some(input) = input.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                                    let _ = input.send(event);
                                }
                            }
                            Err(e) => eprintln!("ignored input message: {e}"),
                        }
                    }
                    DataChannelEvent::OnClose => break,
                    _ => {}
                }
            }
        }));
    }
}

type InputSlot = Arc<Mutex<Option<std::sync::mpsc::Sender<input::InputEvent>>>>;

/// Stops a background task when the session that owns it ends.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Sound already being sent to a device, by program (0 for the whole PC), so
/// two windows of one app don't both play its sound.
static SOUND_TAKEN: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());

/// Holds a device's claim on a program's sound; let go when dropped.
struct SoundClaim(String, u32);

impl Drop for SoundClaim {
    fn drop(&mut self) {
        SOUND_TAKEN.lock().unwrap_or_else(|e| e.into_inner()).retain(|(d, p)| !(*d == self.0 && *p == self.1));
    }
}

/// Starts capturing the sound for `source`: the whole PC for a screen, the
/// app's own sound for a window.
async fn start_sound(source: Source, device: &str) -> Result<(audio::Capture, mpsc::Receiver<Vec<u8>>, SoundClaim), String> {
    let (target, pid) = match source {
        Source::Desktop(_) => (audio::Target::Everything, 0),
        Source::Window(hwnd) => {
            let pid = audio::window_process(hwnd);
            (audio::Target::Process(pid), pid)
        }
    };
    {
        let mut taken = SOUND_TAKEN.lock().unwrap_or_else(|e| e.into_inner());
        if taken.iter().any(|(d, p)| d == device && *p == pid) {
            return Err("This app's sound is already playing in its other window.".into());
        }
        taken.push((device.to_string(), pid));
    }
    let claim = SoundClaim(device.to_string(), pid);
    match tokio::task::spawn_blocking(move || audio::start(target)).await {
        Ok(Ok((capture, packets))) => Ok((capture, packets, claim)),
        Ok(Err(e)) => Err(format!("Sound is not available: {e:#}")),
        Err(e) => Err(format!("Sound is not available: {e}")),
    }
}

/// Answers a viewer's WebRTC offer and starts streaming `source` once connected.
/// `ice` is empty for a viewer on the local network or Tailscale. For one that
/// came through the rendezvous server it holds the STUN and TURN servers that
/// find a path across the internet.
/// Counts an SDP's ICE candidates by kind, for the log: "relay udp v4 ×2,
/// srflx udp v4 ×1". Addresses are left out.
fn candidate_kinds(sdp: &str) -> String {
    let mut kinds: Vec<(String, usize)> = Vec::new();
    for line in sdp.lines().filter(|line| line.starts_with("a=candidate:")) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(transport), Some(address), Some(kind)) = (fields.get(2), fields.get(4), fields.get(7)) else { continue };
        let family = if address.ends_with(".local") {
            "hidden"
        } else if address.contains(':') {
            "v6"
        } else {
            "v4"
        };
        let label = format!("{kind} {} {family}", transport.to_ascii_lowercase());
        match kinds.iter_mut().find(|(known, _)| *known == label) {
            Some((_, count)) => *count += 1,
            None => kinds.push((label, 1)),
        }
    }
    if kinds.is_empty() {
        return "no addresses at all".into();
    }
    kinds.iter().map(|(label, count)| format!("{label} ×{count}")).collect::<Vec<_>>().join(", ")
}

/// Starts capturing and encoding `source` at `quality`.
fn start_video(
    source: Source,
    quality: Quality,
    keyframe: Arc<AtomicBool>,
    shown: desktop::SharedRect,
) -> Result<(capture::Pipeline, mpsc::Receiver<capture::EncodedFrame>)> {
    match source {
        Source::Window(hwnd) => {
            let started = capture::start(hwnd, quality, keyframe)?;
            println!("streaming window {hwnd:#x} ({})", quality.name());
            Ok(started)
        }
        Source::Desktop(screen) => {
            let started = desktop::start(screen, quality, keyframe, shown)?;
            println!("streaming the console desktop ({screen:?}, {})", quality.name());
            Ok(started)
        }
    }
}

pub async fn create(
    source: Source,
    offer: RTCSessionDescription,
    owner: Owner,
    ice: Vec<crate::rendezvous::IceServer>,
    quality: Quality,
) -> Result<RTCSessionDescription> {
    // Refuse early, before any network setup, if the device has too many open.
    {
        let key = source.key();
        let open = ACTIVE
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.device_id == owner.device_id && a.source != key)
            .count();
        if open >= MAX_SESSIONS_PER_DEVICE {
            return Err(TooMany.into());
        }
    }
    let video_codec = RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90000,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                .to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: 102,
        ..Default::default()
    };

    let audio_codec = RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48000,
            channels: 2,
            sdp_fmtp_line: "minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1".to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: 111,
        ..Default::default()
    };

    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(video_codec.clone(), RtpCodecKind::Video)?;
    media_engine.register_codec(audio_codec.clone(), RtpCodecKind::Audio)?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
    // Last in the chain, so the built-in interceptors see all RTCP first.
    let registry = registry.with(Slot::from(14_000), KeyframeRequestForwarder::default());

    // A session through the rendezvous server crosses networks. Its video
    // path is the part most likely to fail, so what each side offered for it
    // is written to the log.
    let away = !ice.is_empty();
    let offered = if away { candidate_kinds(&offer.sdp) } else { String::new() };
    let servers: Vec<RTCIceServer> = ice
        .into_iter()
        .map(|s| RTCIceServer { urls: s.urls, username: s.username, credential: s.credential, ..Default::default() })
        .collect();
    let config = RTCConfigurationBuilder::new().with_ice_servers(servers).build();

    let (gathered_tx, mut gathered_rx) = mpsc::channel::<()>(1);
    let (connected_tx, mut connected_rx) = mpsc::channel::<()>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<&'static str>(4);
    let (sound_tx, mut sound_rx) = mpsc::channel::<bool>(4);
    let (quality_tx, mut quality_rx) = mpsc::channel::<Quality>(4);
    let (hidden_tx, mut hidden_rx) = mpsc::channel::<bool>(4);
    let mut quality = quality;
    let channel: Arc<Mutex<Option<Arc<dyn DataChannel>>>> = Default::default();

    // The desktop area on screen, shared so input lands where the picture shows.
    let shown: desktop::SharedRect = Default::default();
    let worker = match source {
        Source::Window(hwnd) => input::spawn_worker(hwnd),
        Source::Desktop(_) => input::spawn_desktop_worker(Arc::clone(&shown)),
    };
    // What privacy mode has to say to the viewer. (One sender is kept for the
    // whole session, so the channel never reads as closed.)
    let (notes_tx, mut notes_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let privacy = (owner.control && matches!(source, Source::Desktop(_))).then(|| {
        Arc::new(crate::privacy::Privacy::new(
            notes_tx.clone(),
            tokio::runtime::Handle::current(),
            owner.name.clone(),
        ))
    });
    let session_privacy = privacy.clone();
    let input: InputSlot = Arc::new(Mutex::new(Some(worker)));
    let input_slot = Arc::clone(&input);
    let lock_on_end: Arc<std::sync::atomic::AtomicBool> = Default::default();
    let used = Arc::new(AtomicU64::new(now_ms()));
    let handler = Arc::new(Handler {
        control: owner.control,
        input,
        gathered: gathered_tx,
        connected: connected_tx,
        done: done_tx.clone(),
        channel: Arc::clone(&channel),
        sound: sound_tx,
        quality: quality_tx,
        hidden: hidden_tx,
        changes: Default::default(),
        away: away.then(|| owner.name.clone()),
        started: Instant::now(),
        lock_on_end: Arc::clone(&lock_on_end),
        desktop: matches!(source, Source::Desktop(_)),
        privacy,
        used: Arc::clone(&used),
    });

    let peer = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_handler(handler)
        .with_runtime(runtime())
        .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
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
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(ssrc),
                    ..Default::default()
                },
                codec: video_codec.rtp_codec.clone(),
                ..Default::default()
            }],
        ),
    )?);
    let sender = peer.add_track(Arc::clone(&track) as Arc<dyn TrackLocal>).await?;

    // Sound, sent only while the viewer has it turned on.
    let audio_ssrc = rand::random::<u32>();
    let audio_track = Arc::new(TrackLocalStaticSample::new(
        Instant::now(),
        MediaStreamTrack::new(
            "owndesk-audio".to_string(),
            "owndesk-audio".to_string(),
            "owndesk-audio".to_string(),
            RtpCodecKind::Audio,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(audio_ssrc),
                    ..Default::default()
                },
                codec: audio_codec.rtp_codec.clone(),
                ..Default::default()
            }],
        ),
    )?);
    let audio_sender = peer.add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal>).await?;

    peer.set_remote_description(offer).await?;
    let answer = peer.create_answer(None).await?;
    peer.set_local_description(answer).await?;

    // Signalling is a single request/response, so wait for all ICE candidates.
    let _ = tokio::time::timeout(Duration::from_secs(5), gathered_rx.recv()).await;
    let local = peer
        .local_description()
        .await
        .ok_or_else(|| anyhow!("no local description was generated"))?;

    if away {
        crate::audit::record(
            crate::audit::Event::Link,
            &format!("video path for \"{}\": the device offered {offered}; this PC offered {}", owner.name, candidate_kinds(&local.sdp)),
        );
    }
    let asked = Instant::now();

    let connected: Arc<AtomicBool> = Default::default();
    let signed_out = || owner.pass.as_ref().is_some_and(|pass| !pass.still_good());
    if signed_out() {
        let _ = peer.close().await;
        return Err(SignedOut.into());
    }
    // Another device's sessions end; so does this device's earlier session of
    // the same window or screen (it was opened again).
    let source_key = source.key();
    end_others(&owner.device_id, "Another device connected to this PC.");
    end_where(
        |a| a.device_id == owner.device_id && a.source == source_key,
        "This was opened again in another window.",
    );
    // Looked at with the list held: whatever signs the device out does that
    // first and ends its sessions second, so this one is either refused here or
    // ended there.
    let refused = {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        let refused = signed_out();
        if !refused {
            active.push(Active {
                done: done_tx.clone(),
                device_id: owner.device_id.clone(),
                source: source_key,
                used: matches!(source, Source::Window(_)).then(|| Arc::clone(&used)),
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
                    if away {
                        crate::audit::record(
                            crate::audit::Event::Link,
                            &format!("video path for \"{}\": no connection was made within 30 seconds", owner.name),
                        );
                    }
                    return Err(anyhow!("viewer did not connect within 30 seconds"));
                }
            }
            if away {
                crate::audit::record(
                    crate::audit::Event::Link,
                    &format!("video path for \"{}\": connected after {:.1} s", owner.name, asked.elapsed().as_secs_f32()),
                );
            }
            if owner.audit {
                crate::audit::record(crate::audit::Event::SessionStarted, &format!("\"{}\" ({}) is {} {}", owner.name, owner.device_id, if owner.control { "controlling" } else { "viewing" }, source.describe()));
            }
            let _bar = hold_bar(&owner);
            connected.store(true, Ordering::SeqCst);

            let payload_type = sender
                .get_parameters()
                .await?
                .rtp_parameters
                .codecs
                .first()
                .map(|codec| codec.payload_type)
                .ok_or_else(|| anyhow!("the viewer's browser did not accept H.264"))?;

            // When the viewer's decoder loses its place it asks for a keyframe.
            let keyframe = Arc::new(AtomicBool::new(false));
            let requests = Arc::clone(&keyframe);
            let feedback = Arc::clone(&track);
            let feedback_task = tokio::spawn(async move {
                while let Some(TrackLocalEvent::OnRtcpPacket(_)) = feedback.poll().await {
                    if !requests.swap(true, Ordering::SeqCst) {
                        println!("viewer asked for a keyframe");
                    }
                }
            });

            let (pipeline, mut frames) = start_video(source, quality, Arc::clone(&keyframe), Arc::clone(&shown))?;
            // Held in an Option so a change of quality can hand it to a thread
            // to be stopped while the next one starts.
            let mut pipeline = Some(pipeline);
            let _stop_feedback = AbortOnDrop(feedback_task);

            // An app window's title changes (a document name, a browser tab);
            // pass it on so the viewer's window can show it.
            let mut title_check = tokio::time::interval(Duration::from_secs(2));
            let mut last_title = String::new();

            // Sound: an older viewer offers no audio, and then there is none.
            let audio_payload = audio_sender
                .get_parameters()
                .await
                .ok()
                .and_then(|p| p.rtp_parameters.codecs.first().map(|c| c.payload_type));
            let mut sound: Option<(audio::Capture, mpsc::Receiver<Vec<u8>>, SoundClaim)> = None;

            // For the viewer's link check: what this PC sends, every 5 s.
            let mut info_tick = tokio::time::interval(Duration::from_secs(5));

            // An administrator prompt is on the secure desktop, out of an app
            // window's reach. The app window used last is told which screen
            // to show instead; a screen's viewer is told when one comes and
            // goes, so it knows when to go back to the app. (Not a view-only
            // device: it couldn't answer the prompt.)
            let admin = owner.control.then(crate::adminprompt::watch);
            let mut admin_tick = tokio::time::interval(Duration::from_millis(500));
            let mut admin_told: Option<bool> = None;
            let (mut frames_sent, mut counted_since) = (0u32, Instant::now());

            // While the viewer is out of sight the picture is stopped (no
            // capture, no encoding, nothing sent), and `hidden_since` says
            // since when. Back in sight, it starts again with a keyframe.
            let mut hidden_since: Option<Instant> = None;
            let mut hidden_check = tokio::time::interval(Duration::from_secs(5));

            loop {
                tokio::select! {
                    reason = done_rx.recv() => {
                        why = reason.unwrap_or(why);
                        break;
                    }
                    note = notes_rx.recv() => {
                        let Some(note) = note else { continue };
                        let open = channel.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        if let Some(open) = open {
                            let _ = open.send_text(&note).await;
                        }
                    }
                    _ = title_check.tick(), if matches!(source, Source::Window(_)) => {
                        let Source::Window(hwnd) = source else { continue };
                        let title = tokio::task::spawn_blocking(move || window_title(hwnd)).await.unwrap_or_default();
                        if title != last_title && !title.trim().is_empty() {
                            let open = channel.lock().unwrap_or_else(|e| e.into_inner()).clone();
                            if let Some(open) = open {
                                let notice = serde_json::json!({ "t": "title", "s": title }).to_string();
                                if open.send_text(&notice).await.is_ok() {
                                    last_title = title;
                                }
                            }
                        }
                    }
                    wanted = hidden_rx.recv() => {
                        let Some(out_of_sight) = wanted else { continue };
                        if out_of_sight {
                            if hidden_since.is_none() {
                                hidden_since = Some(Instant::now());
                                if let Some(old) = pipeline.take() {
                                    let _ = tokio::task::spawn_blocking(move || old.stop_and_wait(RESTART_WAIT)).await;
                                }
                                println!("viewer out of sight: picture stopped");
                            }
                            continue;
                        }
                        if hidden_since.take().is_none() || pipeline.is_some() {
                            continue;
                        }
                        let (keyframe, shown) = (Arc::clone(&keyframe), Arc::clone(&shown));
                        match tokio::task::spawn_blocking(move || start_video(source, quality, keyframe, shown)).await {
                            Ok(Ok((started, receiver))) => {
                                pipeline = Some(started);
                                frames = receiver;
                                println!("viewer back in sight: picture started again");
                            }
                            Ok(Err(e)) => {
                                eprintln!("could not start the picture again: {e:#}");
                                why = match source {
                                    Source::Window(_) => "The window was closed on the PC.",
                                    Source::Desktop(_) => "The picture couldn't be started again.",
                                };
                                break;
                            }
                            Err(e) => {
                                eprintln!("could not start the picture again: {e}");
                                why = "The picture couldn't be started again.";
                                break;
                            }
                        }
                    }
                    _ = hidden_check.tick(), if hidden_since.is_some() => {
                        // Sound may be wanted from a phone in a pocket.
                        if sound.is_none() && hidden_since.is_some_and(|since| since.elapsed() >= HIDDEN_ALLOWED) {
                            why = ENDED_HIDDEN;
                            break;
                        }
                    }
                    _ = admin_tick.tick(), if admin.is_some() => {
                        // Out of sight: say nothing yet, and say it once the
                        // viewer is back if the prompt is still up.
                        if hidden_since.is_some() {
                            continue;
                        }
                        let Some(up) = admin.as_ref().and_then(|admin| *admin.borrow()) else {
                            continue; // not looked yet
                        };
                        if admin_told == Some(up) {
                            continue;
                        }
                        let notice = match source {
                            Source::Desktop(_) => serde_json::json!({ "t": "admin", "on": up }),
                            Source::Window(_) if !up => {
                                admin_told = Some(false);
                                continue;
                            }
                            Source::Window(hwnd) => {
                                if !used_last(&owner.device_id, &used) {
                                    continue; // another of this device's windows says so
                                }
                                let screen = tokio::task::spawn_blocking(move || crate::adminprompt::screen_of(hwnd)).await.unwrap_or(1);
                                serde_json::json!({ "t": "admin", "on": true, "screen": screen })
                            }
                        };
                        let open = channel.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        if let Some(open) = open {
                            if open.send_text(&notice.to_string()).await.is_ok() {
                                admin_told = Some(up);
                                if up {
                                    println!("an administrator prompt is up: told \"{}\"", owner.name);
                                }
                            }
                        }
                    }
                    _ = info_tick.tick() => {
                        let seconds = counted_since.elapsed().as_secs_f64().max(0.5);
                        // `target_fps` is what this PC keeps up with, which
                        // may be less than the quality setting's own rate.
                        let notice = serde_json::json!({
                            "t": "info",
                            "encoder": crate::encoder::last_used(),
                            "sent_fps": (f64::from(frames_sent) / seconds * 10.0).round() / 10.0,
                            "target_fps": pipeline.as_ref().map_or(quality.fps(), |p| p.fps()),
                            "target_kbps": quality.bitrate_bps() / 1000,
                            "quality": quality.name(),
                            "quality_fps": quality.fps(),
                            "sound": sound.is_some(),
                        });
                        (frames_sent, counted_since) = (0, Instant::now());
                        let open = channel.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        if let Some(open) = open {
                            let _ = open.send_text(&notice.to_string()).await;
                        }
                    }
                    wanted = quality_rx.recv() => {
                        let Some(wanted) = wanted else { continue };
                        let mut why_not = None;
                        if wanted != quality && pipeline.is_none() {
                            // Out of sight: used when the picture starts again.
                            quality = wanted;
                        } else if wanted != quality {
                            // The frame rate is set when an encoder (and a
                            // window capture) is made, so another quality
                            // takes a new capture and encoder. The connection
                            // and its video track carry on, and the new
                            // encoder starts with a keyframe.
                            let (old, previous) = (pipeline.take(), quality);
                            let (keyframe, shown) = (Arc::clone(&keyframe), Arc::clone(&shown));
                            let restarted = tokio::task::spawn_blocking(move || {
                                if let Some(old) = old {
                                    old.stop_and_wait(RESTART_WAIT);
                                }
                                match start_video(source, wanted, Arc::clone(&keyframe), Arc::clone(&shown)) {
                                    Ok(started) => Ok((started, wanted)),
                                    Err(e) => {
                                        eprintln!("could not change the picture quality: {e:#}");
                                        // Carry on as before, if that still works.
                                        start_video(source, previous, keyframe, shown).map(|started| (started, previous))
                                    }
                                }
                            })
                            .await;
                            match restarted {
                                Ok(Ok(((started, receiver), now))) => {
                                    pipeline = Some(started);
                                    frames = receiver;
                                    if now != wanted {
                                        why_not = Some("The picture quality couldn't be changed.");
                                    }
                                    quality = now;
                                }
                                Ok(Err(e)) => {
                                    eprintln!("could not restart the picture: {e:#}");
                                    why = "The picture couldn't be started again.";
                                    break;
                                }
                                Err(e) => {
                                    eprintln!("could not restart the picture: {e}");
                                    why = "The picture couldn't be started again.";
                                    break;
                                }
                            }
                        }
                        // Say what is in use now, so the viewer knows this
                        // host has quality settings.
                        let mut notice = serde_json::json!({
                            "t": "quality",
                            "q": quality.name(),
                            "fps": quality.fps(),
                            "kbps": quality.bitrate_bps() / 1000,
                        });
                        if let Some(why_not) = why_not {
                            notice["why"] = why_not.into();
                        }
                        let open = channel.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        if let Some(open) = open {
                            let _ = open.send_text(&notice.to_string()).await;
                        }
                    }
                    wanted = sound_rx.recv() => {
                        let Some(on) = wanted else { continue };
                        if !on {
                            sound = None; // stops the capture
                            continue;
                        }
                        if sound.is_some() {
                            continue;
                        }
                        let answer = match audio_payload {
                            None => Err("This viewer can't play sound; update the owndesk app.".to_string()),
                            Some(_) => start_sound(source, &owner.device_id).await,
                        };
                        let notice = match answer {
                            Ok(started) => {
                                sound = Some(started);
                                serde_json::json!({ "t": "sound", "on": true })
                            }
                            Err(why) => serde_json::json!({ "t": "sound", "on": false, "why": why }),
                        };
                        let open = channel.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        if let Some(open) = open {
                            let _ = open.send_text(&notice.to_string()).await;
                        }
                    }
                    packet = async {
                        match sound.as_mut() {
                            Some((_, packets, _)) => packets.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let (Some(packet), Some(payload_type)) = (packet, audio_payload) else {
                            sound = None; // the capture stopped
                            continue;
                        };
                        let sample = Sample {
                            data: bytes::Bytes::from(packet),
                            duration: Duration::from_millis(20),
                            ..Sample::new(Instant::now())
                        };
                        let _ = audio_track.sample_writer(audio_ssrc, payload_type).write_sample(&sample).await;
                    }
                    frame = frames.recv(), if pipeline.is_some() => {
                        let Some(frame) = frame else { // window closed
                            why = "The window was closed on the PC.";
                            break;
                        };
                        let sample = Sample {
                            data: frame.data,
                            duration: frame.duration,
                            ..Sample::new(Instant::now())
                        };
                        frames_sent += 1;
                        if let Err(e) = track.sample_writer(ssrc, payload_type).write_sample(&sample).await {
                            eprintln!("send error: {e}");
                        }
                    }
                }
            }
            anyhow::Ok(())
        }
        .await;

        if let Err(e) = outcome {
            eprintln!("session ended: {e}");
        } else {
            println!("session ended");
        }
        if owner.audit {
            crate::audit::record(
                crate::audit::Event::SessionEnded,
                &format!("\"{}\" ({}) {}: {}", owner.name, owner.device_id, source.describe(), why.trim_end_matches('.')),
            );
        }
        ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).retain(|a| !a.done.same_channel(&mine));
        let _ = ended_sender().send((owner.device_id.clone(), source.key(), why));
        // Privacy mode ends with the session: the screens are shown and the
        // keyboard and mouse freed before anything else.
        if let Some(privacy) = &session_privacy {
            privacy.end();
        }
        drop(notes_tx);
        // "Lock when I disconnect": however the session ended (a lost
        // connection included), once the device has nothing else open here.
        if owner.control && lock_on_end.load(std::sync::atomic::Ordering::Relaxed) {
            let still_here = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|a| a.device_id == owner.device_id);
            if !still_here {
                println!("locking the PC: \"{}\" asked for that when its session ends ({})", owner.name, if crate::keys::lock() { "done" } else { "failed" });
            }
        }
        // Stop the input thread once it has applied what is queued.
        input_slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        // Tell the viewer why, so it doesn't sit on a frozen picture.
        let open = channel.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(open) = open {
            let mut notice = serde_json::json!({ "t": "end", "why": why });
            if why == ENDED_HIDDEN {
                notice["hidden"] = true.into(); // open it again once back in sight
            }
            let notice = notice.to_string();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waiting_for_a_session_that_is_not_open_answers_at_once() {
        let why = tokio::time::timeout(Duration::from_secs(1), window_session_ended("no-such-device", 0x1234)).await;
        assert_eq!(why.ok(), Some("The session had already ended."));
    }

    #[tokio::test]
    async fn the_end_of_an_open_window_session_is_passed_on_with_its_reason() {
        let (done, _rx) = mpsc::channel(1);
        let key = Source::Window(0x5678).key();
        ACTIVE.lock().unwrap().push(Active {
            done,
            device_id: "test-device".into(),
            source: key.clone(),
            used: None,
            control: true,
            unattended: false,
            connected: Default::default(),
        });
        let waiting = tokio::spawn(async { window_session_ended("test-device", 0x5678).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Another device's end, and another window's, are not this one.
        let _ = ended_sender().send(("other-device".into(), key.clone(), "no"));
        let _ = ended_sender().send(("test-device".into(), Source::Window(0x9999).key(), "no"));
        ACTIVE.lock().unwrap().retain(|a| a.device_id != "test-device");
        let _ = ended_sender().send(("test-device".into(), key, ENDED_HIDDEN));
        let why = tokio::time::timeout(Duration::from_secs(1), waiting).await.expect("answered").expect("ran");
        assert_eq!(why, ENDED_HIDDEN);
    }
}
