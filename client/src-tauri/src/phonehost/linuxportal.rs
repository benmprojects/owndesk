//! A Wayland desktop as a host: its screen and input through the desktop's
//! own screen sharing service, the portal (xdg-desktop-portal, its
//! ScreenCast and RemoteDesktop parts), which GNOME and KDE Plasma provide.
//!
//! On Wayland no program may read the screen or press keys by itself: the
//! desktop asks the person at the computer. So the first time a device
//! connects, someone here has to choose to share the screen and allow
//! control. The desktop then hands back a token that lets OwnDesk skip the
//! question next time (kept in the host's folder); a desktop that keeps no
//! such tokens asks every time.
//!
//! * the picture: the shared monitor as a PipeWire stream, with the pointer
//!   drawn in by the desktop, read with GStreamer and made into H.264 by
//!   `linuxside::Pictures`, as on X11;
//! * input: to the portal, keys by their place on the keyboard (Linux's own
//!   key numbers), typed text by what it says, the pointer to a place on the
//!   shared monitor;
//! * the clipboard stays on X11's (`linuxside.rs`), which the desktop passes
//!   on to Wayland programs where XWayland runs.

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, ResponseError, Session};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{bridge, linuxside};

/// Linux's numbers for the mouse buttons (input-event-codes.h).
const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
const BTN_MIDDLE: i32 = 0x112;
const KEY_LEFTSHIFT: i32 = 42;

/// The file in the host's folder that keeps the desktop's permission token.
const TOKEN_FILE: &str = "wayland-screen-token.txt";

/// Whether this computer's screen is shown through the portal: in a Wayland
/// session, unless told to use X11 anyway (`OWNDESK_SCREEN=x11`, or the
/// older `OWNDESK_ANY_SCREEN`, which tests under WSL use).
pub fn wanted() -> bool {
    static WANTED: OnceLock<bool> = OnceLock::new();
    *WANTED.get_or_init(|| {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let asked = var("OWNDESK_SCREEN").or_else(|| var("OWNDESK_ANY_SCREEN").map(|_| "x11".into()));
        choose(asked.as_deref(), var("XDG_SESSION_TYPE").as_deref(), var("WAYLAND_DISPLAY").is_some())
    })
}

/// The choice behind `wanted`: what was asked for, the session's type, and
/// whether there is a Wayland display.
fn choose(asked: Option<&str>, session_type: Option<&str>, wayland_display: bool) -> bool {
    match asked.map(str::to_ascii_lowercase).as_deref() {
        Some("x11") => return false,
        Some("wayland") | Some("portal") => return true,
        _ => {}
    }
    match session_type.map(str::to_ascii_lowercase).as_deref() {
        Some("wayland") => true,
        Some("x11") => false,
        // Started from somewhere that did not say (a terminal, a script).
        _ => wayland_display,
    }
}

/// Where all talk with the portal runs. One, kept for as long as the app
/// runs: the portal library keeps a single connection to the desktop for the
/// whole program, and that connection lives on the runtime that opened it.
fn runtime() -> Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let made = tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("owndesk-portal").enable_all().build()?;
    Ok(RUNTIME.get_or_init(|| made))
}

/// Why this Wayland desktop cannot be shown, if it cannot: whether its
/// portal offers screen sharing with remote control.
pub fn usable() -> Result<(), String> {
    // On a thread of its own: this may be called from inside the app's own
    // async runtime, which cannot wait on another.
    let asked = std::thread::spawn(|| -> Result<u32, String> {
        runtime().map_err(|e| e.to_string())?.block_on(async {
            let check = async {
                let desktop = RemoteDesktop::new().await.map_err(|e| e.to_string())?;
                Screencast::new().await.map_err(|e| e.to_string())?;
                // The service can be there with nothing behind it for this
                // desktop: then it offers no keyboard or pointer.
                let devices = desktop.available_device_types().await.map_err(|e| e.to_string())?;
                if !devices.contains(DeviceType::KEYBOARD | DeviceType::POINTER) {
                    return Err("it offers no remote keyboard and mouse here".to_string());
                }
                Ok(desktop.version())
            };
            tokio::time::timeout(Duration::from_secs(10), check).await.unwrap_or_else(|_| Err("it did not answer".into()))
        })
    })
    .join()
    .unwrap_or_else(|_| Err("the check failed".into()));
    asked.map(|_| ()).map_err(|e| {
        format!(
            "This computer's desktop runs on Wayland, where OwnDesk needs the desktop's screen sharing service \
             (xdg-desktop-portal, with remote desktop) to show it, and that is not available here ({e}). \
             GNOME and KDE Plasma have it. On another desktop, choose an \"Xorg\" or \"X11\" session when you sign in, if it offers one."
        )
    })
}

// ── the desktop's permission token ───────────────────────────────────

fn token_path() -> PathBuf {
    super::store::data_dir().join(TOKEN_FILE)
}

fn read_token(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

/// Keeps the token for next time, or forgets the old one: a token is good
/// for one use, and the desktop gives a new one each time.
fn write_token(path: &Path, token: Option<&str>) {
    let kept = match token.filter(|t| !t.is_empty()) {
        Some(token) => super::store::write_atomic(path, token.as_bytes()).map_err(|e| format!("{e:#}")),
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        },
    };
    if let Err(e) = kept {
        eprintln!("screen: could not keep the desktop's permission: {e}");
    }
}

// ── input ────────────────────────────────────────────────────────────

/// One thing to do with the portal's keyboard and pointer.
#[derive(Debug, PartialEq)]
enum Input {
    /// The pointer to a place, 0..1 across and down the picture.
    Point(f64, f64),
    /// A mouse button (Linux's number), down or up.
    Button(i32, bool),
    /// The wheel, in the viewer's units (100 a notch).
    Wheel(f64, f64),
    /// A key by its place (Linux's number), down or up.
    Key(i32, bool),
    /// Text, by what it says.
    Text(String),
    /// Let go of everything held (the session ended).
    Release,
}

/// Where input goes while the portal session is open.
static LINK: Mutex<Option<mpsc::UnboundedSender<Input>>> = Mutex::new(None);

fn link(input: Input) {
    if let Some(link) = LINK.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = link.send(input);
    }
}

/// One of the viewer's input messages, as `linuxside::input` takes them.
pub fn input(event: &Value) -> Result<()> {
    for one in translate(event) {
        link(one);
    }
    Ok(())
}

/// Lets go of every key and button a viewer left held.
pub fn release() {
    link(Input::Release);
}

/// A key's place (the browser's name for it) as Linux numbers it: X's
/// number less 8.
fn evdev_key(code: &str) -> Option<i32> {
    linuxside::key_at(code).map(|x| i32::from(x) - 8)
}

/// What a viewer's input message asks the portal to do.
fn translate(event: &Value) -> Vec<Input> {
    let number = |name: &str| event[name].as_f64().unwrap_or(0.0);
    let at = Input::Point(number("x"), number("y"));
    // Browser buttons: 0 left, 1 middle, 2 right.
    let button = match event["b"].as_u64().unwrap_or(0) {
        1 => BTN_MIDDLE,
        2 => BTN_RIGHT,
        _ => BTN_LEFT,
    };
    match event["t"].as_str().unwrap_or("") {
        "mm" => vec![at],
        "md" | "mu" => vec![at, Input::Button(button, event["t"] == "md")],
        "wh" => vec![at, Input::Wheel(number("dx"), number("dy"))],
        "kd" | "ku" => event["code"].as_str().and_then(evdev_key).map(|code| vec![Input::Key(code, event["t"] == "kd")]).unwrap_or_default(),
        "tx" => vec![Input::Text(event["s"].as_str().unwrap_or("").to_string())],
        _ => Vec::new(),
    }
}

/// A place given as 0..1 across and down the picture, in the shared
/// monitor's own units (its size on the desktop), as the portal takes it.
fn place(x: f64, y: f64, (width, height): (f64, f64)) -> (f64, f64) {
    let at = |part: f64, whole: f64| (part.clamp(0.0, 1.0) * whole).min(whole - 1.0).max(0.0);
    (at(x, width), at(y, height))
}

/// The portal session's keyboard and pointer, and what is held down on them.
struct Remote<'a> {
    desktop: &'a RemoteDesktop,
    session: &'a Session<RemoteDesktop>,
    /// The PipeWire stream the pointer's places are on, and its size.
    stream: u32,
    size: Option<(f64, f64)>,
    keys: Vec<i32>,
    buttons: Vec<i32>,
    wheel: (f64, f64),
}

fn state(down: bool) -> KeyState {
    if down { KeyState::Pressed } else { KeyState::Released }
}

impl Remote<'_> {
    async fn apply(&mut self, input: Input) -> ashpd::Result<()> {
        let (desktop, session) = (self.desktop, self.session);
        match input {
            Input::Point(x, y) => {
                // The monitor's size on the desktop, or failing that the picture's.
                let size = self.size.unwrap_or_else(|| {
                    let (w, h) = linuxside::picture_size();
                    (f64::from(w.max(1)), f64::from(h.max(1)))
                });
                let (x, y) = place(x, y, size);
                desktop.notify_pointer_motion_absolute(session, self.stream, x, y, Default::default()).await
            }
            Input::Button(button, down) => {
                held(&mut self.buttons, button, down);
                desktop.notify_pointer_button(session, button, state(down), Default::default()).await
            }
            Input::Wheel(dx, dy) => {
                for (amount, delta, axis) in [(&mut self.wheel.1, dy, Axis::Vertical), (&mut self.wheel.0, dx, Axis::Horizontal)] {
                    let steps = linuxside::notches(amount, delta);
                    if steps != 0 {
                        desktop.notify_pointer_axis_discrete(session, axis, steps, Default::default()).await?;
                    }
                }
                Ok(())
            }
            Input::Key(code, down) => {
                held(&mut self.keys, code, down);
                desktop.notify_keyboard_keycode(session, code, state(down), Default::default()).await
            }
            Input::Text(text) => {
                // The desktop finds the key for each character, with Shift
                // or whatever else it needs.
                for c in text.chars() {
                    let keysym = linuxside::keysym_of(c) as i32;
                    desktop.notify_keyboard_keysym(session, keysym, KeyState::Pressed, Default::default()).await?;
                    desktop.notify_keyboard_keysym(session, keysym, KeyState::Released, Default::default()).await?;
                }
                Ok(())
            }
            Input::Release => {
                for code in std::mem::take(&mut self.keys) {
                    desktop.notify_keyboard_keycode(session, code, KeyState::Released, Default::default()).await?;
                }
                for button in std::mem::take(&mut self.buttons) {
                    desktop.notify_pointer_button(session, button, KeyState::Released, Default::default()).await?;
                }
                Ok(())
            }
        }
    }
}

/// Notes a key or button going down or up.
fn held(list: &mut Vec<i32>, what: i32, down: bool) {
    if down {
        if !list.contains(&what) {
            list.push(what);
        }
    } else {
        list.retain(|held| *held != what);
    }
}

// ── the session ──────────────────────────────────────────────────────

/// Shows the screen through the portal until the screen started as
/// `generation` is stopped (as `linuxside::capture` does on X11).
pub(super) fn run(generation: u64) -> Result<()> {
    runtime()?.block_on(session(generation))
}

/// Resolves once the screen started as `generation` is no longer wanted.
async fn stopped(generation: u64) {
    while linuxside::current(generation) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn session(generation: u64) -> Result<()> {
    let desktop = RemoteDesktop::new().await.context("the desktop's remote desktop service did not answer")?;
    let screencast = Screencast::new().await.context("the desktop's screen sharing service did not answer")?;
    let session = desktop.create_session(Default::default()).await.context("the desktop would not start a remote desktop session")?;
    let result = share(&desktop, &screencast, &session, generation).await;
    let _ = session.close().await;
    result
}

async fn share(desktop: &RemoteDesktop, screencast: &Screencast, session: &Session<RemoteDesktop>, generation: u64) -> Result<()> {
    // Asking to be remembered needs version 2 of the remote desktop portal.
    let path = token_path();
    let remembers = desktop.version() >= 2;
    let token = if remembers { read_token(&path) } else { None };
    let mut devices = SelectDevicesOptions::default().set_devices(DeviceType::KEYBOARD | DeviceType::POINTER);
    if remembers {
        devices = devices.set_persist_mode(PersistMode::ExplicitlyRevoked).set_restore_token(token.as_deref());
    }
    desktop.select_devices(session, devices).await?.response().context("the desktop refused keyboard and mouse control")?;
    let mut sources = SelectSourcesOptions::default().set_sources(SourceType::MONITOR).set_multiple(false);
    if screencast.available_cursor_modes().await.is_ok_and(|modes| modes.contains(CursorMode::EMBEDDED)) {
        sources = sources.set_cursor_mode(CursorMode::EMBEDDED);
    }
    screencast.select_sources(session, sources).await?.response().context("the desktop refused to share the screen")?;

    if token.is_none() {
        bridge::deliver_event(json!({ "t": "notice", "s": "Waiting for someone at this computer to allow sharing its screen and control." }));
    }
    // This waits for the person at the computer, for as long as they take
    // (or until the viewer gives up).
    let started = tokio::select! {
        started = desktop.start(session, None, Default::default()) => started?,
        _ = stopped(generation) => return Ok(()),
    };
    let chosen = match started.response() {
        Ok(chosen) => chosen,
        Err(ashpd::Error::Response(ResponseError::Cancelled)) => {
            bail!("the person at this computer chose not to share it")
        }
        Err(e) => return Err(e).context("the desktop did not share it"),
    };
    if remembers {
        write_token(&path, chosen.restore_token());
    }
    let stream = chosen.streams().first().ok_or_else(|| anyhow!("the desktop shared no screen"))?;
    if !chosen.devices().contains(DeviceType::POINTER | DeviceType::KEYBOARD) {
        bridge::deliver_event(json!({ "t": "notice", "s": "This computer shares its screen, but its desktop did not allow control." }));
    }
    let node = stream.pipe_wire_node_id();
    let size = stream.size().filter(|(w, h)| *w > 0 && *h > 0).map(|(w, h)| (f64::from(w), f64::from(h)));
    let pipewire = screencast.open_pipe_wire_remote(session, Default::default()).await.context("could not open the screen's stream")?;

    let video = std::thread::Builder::new().name("owndesk-wayland-video".into()).spawn(move || video(pipewire, node, generation))?;
    let (sender, mut inputs) = mpsc::unbounded_channel();
    *LINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender.clone());
    let mut remote = Remote { desktop, session, stream: node, size, keys: Vec::new(), buttons: Vec::new(), wheel: (0.0, 0.0) };
    // GNOME drops the first keys of a new remote keyboard while it sets it
    // up: a tap of Shift, which types nothing, goes first instead.
    if remote.apply(Input::Key(KEY_LEFTSHIFT, true)).await.is_ok() {
        let _ = remote.apply(Input::Key(KEY_LEFTSHIFT, false)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let mut check = tokio::time::interval(Duration::from_millis(200));
    while linuxside::current(generation) && !video.is_finished() {
        tokio::select! {
            input = inputs.recv() => {
                let Some(input) = input else { break };
                if let Err(e) = remote.apply(input).await {
                    eprintln!("input: {e}");
                }
            }
            _ = check.tick() => {}
        }
    }
    // Unless a newer session has already put its own link in.
    {
        let mut link = LINK.lock().unwrap_or_else(|e| e.into_inner());
        if link.as_ref().is_some_and(|l| l.same_channel(&sender)) {
            *link = None;
        }
    }
    let _ = remote.apply(Input::Release).await;
    while !video.is_finished() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    video.join().map_err(|_| anyhow!("the screen reader stopped unexpectedly"))?
}

// ── the picture ──────────────────────────────────────────────────────

/// A picture's rows without the padding a stream may add at the end of
/// each, cut to even sizes (as H.264 wants).
fn tight(data: &[u8], width: usize, height: usize, stride: usize) -> Option<(Vec<u8>, usize, usize)> {
    let (even_width, even_height) = (width & !1, height & !1);
    if even_width < 16 || even_height < 16 || stride < width * 4 || data.len() < stride * (height - 1) + width * 4 {
        return None;
    }
    let mut picture = Vec::with_capacity(even_width * even_height * 4);
    for row in data.chunks(stride).take(even_height) {
        picture.extend_from_slice(&row[..even_width * 4]);
    }
    Some((picture, even_width, even_height))
}

/// Reads the shared monitor's PipeWire stream and sends it on, at up to 30
/// pictures a second. `pipewire` is the connection the portal opened.
fn video(pipewire: OwnedFd, node: u32, generation: u64) -> Result<()> {
    gst::init().context("GStreamer could not start")?;
    let description = format!(
        "pipewiresrc fd={} path={node} do-timestamp=true ! videoconvert ! video/x-raw,format=BGRx \
         ! appsink name=out sync=false max-buffers=1 drop=true",
        pipewire.as_raw_fd()
    );
    let pipeline = gst::parse::launch(&description)
        .map_err(|e| {
            if e.to_string().contains("pipewiresrc") {
                anyhow!("GStreamer's PipeWire plugin is missing (install gstreamer1.0-pipewire)")
            } else {
                anyhow!("{e}")
            }
        })?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    let sink = pipeline
        .by_name("out")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        .ok_or_else(|| anyhow!("the screen pipeline has no end"))?;
    let bus = pipeline.bus().ok_or_else(|| anyhow!("the screen pipeline has no bus"))?;
    let result = (|| -> Result<()> {
        if pipeline.set_state(gst::State::Playing).is_err() {
            bail!(super::linuxsound::bus_error(&bus).unwrap_or_else(|| "the screen's stream could not be opened".into()));
        }
        let mut pictures = linuxside::Pictures::new();
        let period = Duration::from_micros(1_000_000 / 30);
        while linuxside::current(generation) {
            if let Some(why) = super::linuxsound::bus_error(&bus) {
                bail!("the screen's stream stopped: {why}");
            }
            // The desktop sends a picture when the screen changes, and
            // nothing while it does not.
            let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) else {
                if sink.is_eos() {
                    bail!("the desktop stopped sharing the screen");
                }
                pictures.answer_key_request()?;
                continue;
            };
            let began = Instant::now();
            let Some(structure) = sample.caps().and_then(|caps| caps.structure(0)) else { continue };
            let (Ok(width), Ok(height)) = (structure.get::<i32>("width"), structure.get::<i32>("height")) else { continue };
            let (width, height) = (width.max(0) as usize, height.max(0) as usize);
            let Some(buffer) = sample.buffer() else { continue };
            let Ok(mapped) = buffer.map_readable() else { continue };
            // Rows are as wide as the picture unless the stream padded them.
            let stride = if height > 0 && mapped.size() % height == 0 { (mapped.size() / height).max(width * 4) } else { width * 4 };
            let Some((picture, width, height)) = tight(mapped.as_slice(), width, height, stride) else { continue };
            drop(mapped);
            pictures.show(picture, width, height)?;
            if let Some(rest) = period.checked_sub(began.elapsed()) {
                std::thread::sleep(rest);
            }
        }
        Ok(())
    })();
    let _ = pipeline.set_state(gst::State::Null);
    drop(pipewire);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_is_chosen_for_a_wayland_session_unless_x11_is_asked_for() {
        assert!(choose(None, Some("wayland"), true));
        assert!(choose(None, Some("Wayland"), false));
        assert!(!choose(None, Some("x11"), true), "an X11 session with a Wayland display about is still X11");
        assert!(!choose(Some("x11"), Some("wayland"), true));
        assert!(choose(Some("wayland"), Some("x11"), false));
        assert!(choose(None, None, true), "no session type: a Wayland display says so");
        assert!(!choose(None, None, false));
    }

    #[test]
    fn keys_go_to_the_portal_as_linux_numbers_them() {
        assert_eq!(evdev_key("KeyA"), Some(30));
        assert_eq!(evdev_key("Enter"), Some(28));
        assert_eq!(evdev_key("Escape"), Some(1));
        assert_eq!(evdev_key("ArrowLeft"), Some(105));
        assert_eq!(evdev_key("MetaLeft"), Some(125));
        assert_eq!(evdev_key("NoSuchKey"), None);
    }

    #[test]
    fn viewer_messages_become_portal_input() {
        let down = translate(&json!({ "t": "md", "b": 2, "x": 0.5, "y": 0.25 }));
        assert_eq!(down, vec![Input::Point(0.5, 0.25), Input::Button(BTN_RIGHT, true)]);
        assert_eq!(translate(&json!({ "t": "mu", "b": 0, "x": 0, "y": 0 }))[1], Input::Button(BTN_LEFT, false));
        assert_eq!(translate(&json!({ "t": "mu", "b": 1, "x": 0, "y": 0 }))[1], Input::Button(BTN_MIDDLE, false));
        assert_eq!(translate(&json!({ "t": "kd", "code": "ShiftLeft" })), vec![Input::Key(42, true)]);
        assert_eq!(translate(&json!({ "t": "ku", "code": "Nope" })), vec![]);
        assert_eq!(translate(&json!({ "t": "wh", "x": 0.1, "y": 0.2, "dx": 0, "dy": 120 }))[1], Input::Wheel(0.0, 120.0));
        assert_eq!(translate(&json!({ "t": "tx", "s": "hé" })), vec![Input::Text("hé".into())]);
        assert_eq!(translate(&json!({ "t": "nav" })), vec![]);
    }

    #[test]
    fn places_land_on_the_shared_monitor() {
        assert_eq!(place(0.5, 0.5, (1920.0, 1080.0)), (960.0, 540.0));
        assert_eq!(place(0.0, 0.0, (1920.0, 1080.0)), (0.0, 0.0));
        // The far edge is the last pixel, not one past it; outside is pulled in.
        assert_eq!(place(1.0, 1.0, (1920.0, 1080.0)), (1919.0, 1079.0));
        assert_eq!(place(-0.5, 7.0, (1280.0, 720.0)), (0.0, 719.0));
    }

    #[test]
    fn the_permission_token_is_kept_and_forgotten() {
        let folder = std::env::temp_dir().join(format!("owndesk-token-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(TOKEN_FILE);
        assert_eq!(read_token(&path), None, "nothing kept yet");
        write_token(&path, Some("abc-123"));
        assert_eq!(read_token(&path).as_deref(), Some("abc-123"));
        write_token(&path, Some("def-456"));
        assert_eq!(read_token(&path).as_deref(), Some("def-456"), "a newer token replaces the used one");
        write_token(&path, None);
        assert_eq!(read_token(&path), None, "a desktop that gave none: the old one is gone");
        write_token(&path, None);
        std::fs::write(&path, "  \n").unwrap();
        assert_eq!(read_token(&path), None, "an empty file is no token");
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn padded_rows_are_made_tight_and_even() {
        // 17 by 17 pixels, rows padded to 80 bytes; each byte says its row.
        let (width, height, stride) = (17usize, 17usize, 80usize);
        let data: Vec<u8> = (0..height).flat_map(|row| vec![row as u8; stride]).collect();
        let (picture, w, h) = tight(&data, width, height, stride).unwrap();
        assert_eq!((w, h), (16, 16));
        assert_eq!(picture.len(), 16 * 16 * 4);
        assert!(picture[..64].iter().all(|&b| b == 0));
        assert!(picture[64 * 15..].iter().all(|&b| b == 15));
        assert!(tight(&data[..100], width, height, stride).is_none(), "too short");
        assert!(tight(&data, 8, 8, 32).is_none(), "too small to show");
    }
}
