//! Captures one window with Windows.Graphics.Capture and encodes it to H.264.
//!
//! Two threads per pipeline:
//!   * the capture thread (owned by `windows-capture`) copies each new frame
//!     of the window into a shared "latest frame" slot;
//!   * the encoder thread ticks at a constant frame rate, converts the latest
//!     frame to YUV when it changed, and encodes it.
//!
//! The encoder ticks at a constant rate on purpose: the RTP packetiser derives
//! timestamps from frame durations, so irregular frame spacing would make the
//! browser's jitter buffer grow and add latency.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use bytes::Bytes;
use tokio::sync::mpsc;
use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use crate::encoder::{self, VideoEncoder};

/// Starting and stopping window captures happen one at a time. Starting a
/// capture while another was still shutting down crashed the process once in
/// testing (an access violation, not a Rust panic). Several captures may run
/// at once (one per open app window); only their starts and stops queue here.
static CAPTURE_TRANSITION: Mutex<()> = Mutex::new(());

/// How often a full keyframe is sent even when nothing asked for one. The
/// viewer normally asks for one when it needs it; this is only a safety net.
const KEYFRAME_INTERVAL: Duration = Duration::from_secs(10);

/// Requests for a keyframe closer together than this are merged into one.
const KEYFRAME_MIN_SPACING: Duration = Duration::from_millis(500);

/// One encoded H.264 access unit (Annex B) and how long it lasts.
pub struct EncodedFrame {
    pub data: Bytes,
    pub duration: Duration,
}

/// A window that can be streamed.
#[derive(serde::Serialize)]
pub struct WindowInfo {
    /// The window handle, as a number the viewer sends back to pick it.
    pub id: usize,
    pub title: String,
    pub process: String,
    /// The app's icon (see `appwin::icon`), so the viewer can show it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Minimised on the PC (it is restored when someone opens it).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub minimised: bool,
}

/// Lists the top-level windows that can be captured.
pub fn list_windows() -> Vec<WindowInfo> {
    let own_pid = std::process::id();
    let mut out = Vec::new();
    for w in Window::enumerate().unwrap_or_default() {
        let title = w.title().unwrap_or_default();
        if title.trim().is_empty() {
            continue;
        }
        if w.process_id().ok() == Some(own_pid) {
            continue;
        }
        let id = w.as_raw_hwnd() as usize;
        out.push(WindowInfo {
            id,
            title,
            process: w.process_name().unwrap_or_default(),
            icon: crate::appwin::icon(id),
            minimised: unsafe {
                windows::Win32::UI::WindowsAndMessaging::IsIconic(windows::Win32::Foundation::HWND(id as *mut std::ffi::c_void)).as_bool()
            },
        });
    }
    out
}

#[derive(Default)]
struct Latest {
    data: Vec<u8>,
    width: usize,
    height: usize,
    generation: u64,
}

#[derive(Default)]
struct Shared {
    latest: Mutex<Latest>,
    closed: AtomicBool,
}

struct Grabber {
    shared: Arc<Shared>,
    scratch: Vec<u8>,
}

impl GraphicsCaptureApiHandler for Grabber {
    type Flags = Arc<Shared>;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self { shared: ctx.flags, scratch: Vec::new() })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        // H.264 4:2:0 needs even dimensions, so drop an odd last row/column.
        let width = frame.width() & !1;
        let height = frame.height() & !1;
        if width < 16 || height < 16 {
            return Ok(());
        }
        let buffer = frame.buffer_crop(0, 0, width, height)?;
        let pixels = buffer.as_nopadding_buffer(&mut self.scratch);

        let mut latest = self.shared.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest.data.clear();
        latest.data.extend_from_slice(pixels);
        latest.width = width as usize;
        latest.height = height as usize;
        latest.generation += 1;
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.shared.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// A running capture + encode pipeline. Dropping it stops both threads.
pub struct Pipeline {
    stop: Arc<AtomicBool>,
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Starts capturing `hwnd` and returns a channel of encoded frames.
///
/// Set `keyframe` to true at any time to make the next frame a keyframe.
pub fn start(
    hwnd: usize,
    fps: u32,
    bitrate_bps: u32,
    keyframe: Arc<AtomicBool>,
) -> Result<(Pipeline, mpsc::Receiver<EncodedFrame>)> {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<EncodedFrame>(4);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

    let thread_stop = stop.clone();
    std::thread::Builder::new()
        .name("owndesk-encode".into())
        .spawn(move || run(hwnd, fps, bitrate_bps, thread_stop, keyframe, tx, ready_tx))?;

    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| anyhow!("capture did not start in time"))??;
    Ok((Pipeline { stop }, rx))
}

fn capture_settings(
    hwnd: usize,
    shared: Arc<Shared>,
    fps: u32,
    secondary: SecondaryWindowSettings,
) -> Settings<Arc<Shared>, Window> {
    Settings::new(
        Window::from_raw_hwnd(hwnd as *mut std::ffi::c_void),
        CursorCaptureSettings::WithCursor,
        DrawBorderSettings::WithoutBorder,
        secondary,
        MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(1.0 / fps as f64)),
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        shared,
    )
}

fn run(
    hwnd: usize,
    fps: u32,
    bitrate_bps: u32,
    stop: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    tx: mpsc::Sender<EncodedFrame>,
    ready: std::sync::mpsc::Sender<Result<()>>,
) {
    encoder::init_thread();
    let shared = Arc::new(Shared::default());
    let starting = CAPTURE_TRANSITION.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

    // Prefer including the app's menus, tooltips and dialogs (Windows 11 24H2+).
    // Fall back to the main window only if this Windows build can't do that.
    let control = match Grabber::start_free_threaded(capture_settings(
        hwnd,
        shared.clone(),
        fps,
        SecondaryWindowSettings::Include,
    )) {
        Ok(c) => Ok(c),
        Err(first) => {
            eprintln!("capture with secondary windows failed ({first}); retrying without");
            Grabber::start_free_threaded(capture_settings(
                hwnd,
                shared.clone(),
                fps,
                SecondaryWindowSettings::Default,
            ))
        }
    };
    let control = match control {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(anyhow!("could not start window capture: {e}")));
            return;
        }
    };
    drop(starting);
    let _ = ready.send(Ok(()));

    // OWNDESK_ENCODER=software forces the CPU encoder, for comparison.
    let mut allow_hardware = !std::env::var("OWNDESK_ENCODER").is_ok_and(|v| v.eq_ignore_ascii_case("software"));

    let interval = Duration::from_secs_f64(1.0 / fps as f64);
    let mut next_tick = Instant::now();
    let mut last_generation = 0u64;
    let mut last_keyframe = Instant::now();
    let mut want_keyframe = false;
    let mut bgra: Vec<u8> = Vec::new();
    let (mut width, mut height) = (0usize, 0usize);
    let mut encoder: Option<VideoEncoder> = None;

    while !stop.load(Ordering::SeqCst) && !shared.closed.load(Ordering::SeqCst) {
        let now = Instant::now();
        if next_tick > now {
            std::thread::sleep(next_tick - now);
        } else if now - next_tick > interval * 4 {
            next_tick = now; // fell behind: don't try to catch up in a burst
        }
        next_tick += interval;

        let mut changed = {
            let mut latest = shared.latest.lock().unwrap_or_else(|e| e.into_inner());
            if latest.generation != last_generation {
                std::mem::swap(&mut bgra, &mut latest.data);
                width = latest.width;
                height = latest.height;
                last_generation = latest.generation;
                true
            } else {
                false
            }
        };
        if width == 0 {
            continue; // no frame from the window yet
        }

        // An encoder handles one frame size: build a new one after a resize.
        if encoder.as_ref().is_none_or(|e| e.size() != (width, height)) {
            encoder = None; // free the GPU session before opening another
            match VideoEncoder::new(width, height, fps, bitrate_bps, allow_hardware) {
                Ok(new) => encoder = Some(new),
                Err(e) => {
                    eprintln!("could not create an encoder: {e:#}");
                    break;
                }
            }
            changed = true;
            want_keyframe = true;
        }
        let active = encoder.as_mut().unwrap();

        if keyframe_requested.swap(false, Ordering::SeqCst) {
            want_keyframe = true;
        }
        let keyframe = (want_keyframe && last_keyframe.elapsed() >= KEYFRAME_MIN_SPACING)
            || last_keyframe.elapsed() >= KEYFRAME_INTERVAL;
        if keyframe {
            last_keyframe = Instant::now();
            want_keyframe = false;
        }

        let was_hardware = active.is_hardware();
        let data = match active.encode(&bgra[..width * height * 4], changed, keyframe) {
            Ok(data) => data,
            Err(e) => {
                eprintln!("encode error: {e:#}");
                want_keyframe = true;
                continue;
            }
        };
        if was_hardware && !active.is_hardware() {
            allow_hardware = false; // it failed once: stay on the CPU for this session
        }
        if data.is_empty() {
            continue;
        }

        match tx.try_send(EncodedFrame { data: Bytes::from(data), duration: interval }) {
            Ok(()) => {}
            // The sender is backed up. This frame is lost, so later frames
            // can't reference it: restart from a keyframe.
            Err(mpsc::error::TrySendError::Full(_)) => want_keyframe = true,
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
    }

    drop(encoder);
    let _stopping = CAPTURE_TRANSITION.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let _ = control.stop();
}
