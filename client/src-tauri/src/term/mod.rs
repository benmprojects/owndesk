//! `owndesk-term`: see and control an OwnDesk host from a terminal.
//!
//! It is the app without a window: the same saved PCs and device key (so on a
//! computer with the OwnDesk app, every PC paired there works here too), the
//! same sign-in over HTTPS pinned to the host's certificate, and the same
//! WebRTC peer the Linux app uses (`nativertc`). The pictures are decoded
//! here (OpenH264) and drawn with the Kitty graphics protocol, Sixel, or
//! coloured half-block characters, whichever the terminal can show.
//!
//! It starts view-only. With control on, keys and the mouse go to the host,
//! and Ctrl+] gets back to this program's own keys.

mod draw;
mod keys;
mod picture;

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use serde_json::{Value, json};

use crate::nativertc;
use crate::store::{self, Host};
use draw::{Blocks, Rgb};
use picture::{Fit, Planes, Video};

const USAGE: &str = "\
owndesk-term: see and control your OwnDesk PCs from a terminal

  owndesk-term                       list the PCs this device is paired with
  owndesk-term <pc> [options]        connect to one (by name, or the start of its name or id)
  owndesk-term windows <pc>          list its screens and windows
  owndesk-term pair <link> [--name N] pair with a PC, using the link its pairing code shows

Options when connecting:
  --screen N           open screen N (1 is the first), or window N if the PC shares windows
  --window TEXT        open the window whose title contains TEXT
  --control            send keys and the mouse to the PC from the start (otherwise view only)
  --quality Q          saver (the default here), balanced or best
  --graphics G         auto (the default), kitty, sixel or blocks
  --fps N              draw at most N pictures a second
  --cell WxH           the terminal's character cell in pixels, if pictures come out the wrong size

Keys while connected:
  View only:  q quit   c control   n / p next or previous screen   1-9 a screen   r redraw   h help
  Control:    everything goes to the PC; Ctrl+] then one of the keys above

On a computer with the OwnDesk app, the PCs paired there are already here.";

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("owndesk-term: {e}");
            std::process::exit(1);
        }
    };
    let code = match runtime.block_on(run(args)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("owndesk-term: {e:#}");
            1
        }
    };
    runtime.shutdown_timeout(Duration::from_millis(500));
    std::process::exit(code);
}

/// The app's errors are "<status> <message>"; the status means nothing here.
fn clean(error: String) -> anyhow::Error {
    let text = match error.split_once(' ') {
        Some((status, rest)) if status.chars().all(|c| c.is_ascii_digit()) => rest.to_string(),
        _ => error,
    };
    anyhow!(text)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Graphics {
    Kitty,
    Sixel,
    Blocks,
}

#[derive(Debug, Default)]
struct Options {
    words: Vec<String>,
    screen: Option<usize>,
    window: Option<String>,
    control: bool,
    quality: Option<String>,
    graphics: Option<String>,
    fps: Option<u32>,
    cell: Option<(u16, u16)>,
    name: Option<String>,
}

fn parse(args: Vec<String>) -> Result<Options> {
    let mut o = Options::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |what: &str| args.next().with_context(|| format!("{arg} needs {what}"));
        match arg.as_str() {
            "--screen" => o.screen = Some(value("a number")?.parse().context("--screen needs a number")?),
            "--window" => o.window = Some(value("some of the window's title")?),
            "--control" => o.control = true,
            "--quality" => {
                let q = value("saver, balanced or best")?;
                if !matches!(q.as_str(), "saver" | "balanced" | "best") {
                    bail!("--quality is saver, balanced or best");
                }
                o.quality = Some(q);
            }
            "--graphics" => {
                let g = value("auto, kitty, sixel or blocks")?;
                if !matches!(g.as_str(), "auto" | "kitty" | "sixel" | "blocks") {
                    bail!("--graphics is auto, kitty, sixel or blocks");
                }
                o.graphics = Some(g);
            }
            "--fps" => o.fps = Some(value("a number")?.parse::<u32>().context("--fps needs a number")?.clamp(1, 60)),
            "--cell" => {
                let text = value("WxH, like 10x20")?;
                let (w, h) = text.split_once('x').context("--cell is WxH, like 10x20")?;
                o.cell = Some((w.parse()?, h.parse()?));
            }
            "--name" => o.name = Some(value("a name")?),
            "-h" | "--help" | "help" if o.words.is_empty() => o.words.push("help".into()),
            flag if flag.starts_with("--") => bail!("unknown option {flag} (see owndesk-term --help)"),
            _ => o.words.push(arg),
        }
    }
    Ok(o)
}

async fn run(args: Vec<String>) -> Result<()> {
    let options = parse(args)?;
    match options.words.first().map(String::as_str) {
        None | Some("list") => list(),
        Some("help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some("pair") => {
            let link = options.words.get(1).context("pair needs the pairing link the PC shows")?.clone();
            let name = options.name.clone().unwrap_or_else(|| format!("{} (terminal)", store::device_name()));
            let host = crate::pair(link, name).await.map_err(clean)?;
            println!("Paired with {}. Connect with: owndesk-term \"{}\"", host.name, host.name);
            Ok(())
        }
        Some("windows") => {
            let host = find(options.words.get(1).context("windows needs a PC's name")?)?;
            sign_in(&host).await?;
            for (i, entry) in entries(&host).await?.iter().enumerate() {
                println!("{:>3}  {:<7} {}", i + 1, entry["kind"].as_str().unwrap_or(""), entry["title"].as_str().unwrap_or(""));
            }
            Ok(())
        }
        Some(word) => {
            let word = if word == "view" { options.words.get(1).context("view needs a PC's name")?.clone() } else { word.to_string() };
            let host = find(&word)?;
            view(host, options).await
        }
    }
}

fn list() -> Result<()> {
    let mut hosts = store::load_hosts();
    if hosts.is_empty() {
        println!("No PCs are paired with this device yet. Pair with one: owndesk-term pair <link>");
        return Ok(());
    }
    hosts.sort_by(|a, b| b.last_connected.cmp(&a.last_connected).then(a.name.cmp(&b.name)));
    let width = hosts.iter().map(|h| h.name.chars().count()).max().unwrap_or(4).max(4);
    println!("{:<width$}  {:<10} {}", "PC", "May", "Last connected");
    for h in hosts {
        let may = if h.perms.control { "control" } else { "view" };
        let when = h.last_connected.map(ago).unwrap_or_else(|| "never".into());
        println!("{:<width$}  {:<10} {}", h.name, may, when);
    }
    Ok(())
}

fn ago(secs: u64) -> String {
    let d = store::now_secs().saturating_sub(secs);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86399 => format!("{} h ago", d / 3600),
        _ => format!("{} days ago", d / 86400),
    }
}

/// A saved PC by its name (any case), the start of its name, or the start of its id.
fn find(query: &str) -> Result<Host> {
    let hosts = store::load_hosts();
    let q = query.to_lowercase();
    let exact: Vec<&Host> = hosts.iter().filter(|h| h.name.to_lowercase() == q).collect();
    let pick = |list: Vec<&Host>| -> Option<Result<Host>> {
        match list.len() {
            0 => None,
            1 => Some(Ok(list[0].clone())),
            _ => Some(Err(anyhow!(
                "\"{query}\" could be {}; give more of the name",
                list.iter().map(|h| h.name.as_str()).collect::<Vec<_>>().join(" or ")
            ))),
        }
    };
    if let Some(found) = pick(exact) {
        return found;
    }
    let starts: Vec<&Host> = hosts.iter().filter(|h| h.name.to_lowercase().starts_with(&q) || h.id.starts_with(&q)).collect();
    if let Some(found) = pick(starts) {
        return found;
    }
    if hosts.is_empty() {
        bail!("no PCs are paired with this device yet (owndesk-term pair <link>)");
    }
    bail!("no PC called \"{query}\" (paired: {})", hosts.iter().map(|h| h.name.as_str()).collect::<Vec<_>>().join(", "))
}

async fn sign_in(host: &Host) -> Result<()> {
    eprintln!("Signing in to {}… (if the PC asks first, someone there has 30 seconds to allow it)", host.name);
    crate::sign_in_to(host).await.map_err(clean)?;
    Ok(())
}

/// The screens and windows the host offers.
async fn entries(host: &Host) -> Result<Vec<Value>> {
    let list = crate::call(host, "GET", "/api/windows", None).await.map_err(clean)?;
    Ok(list.as_array().cloned().unwrap_or_default())
}

// ── the connection ─────────────────────────────────────────────────────────

/// What the viewing loop is told about: the peer's news and pictures (tagged
/// with the connection they belong to, so a closed one's stragglers are
/// ignored), and the terminal's keys, mouse and size.
enum Message {
    Event(u32, Value),
    Picture(u32, Vec<u8>),
    Key(KeyEvent),
    Mouse(MouseEvent),
    Resized,
}

struct TermSink {
    generation: u32,
    to: mpsc::Sender<Message>,
}

impl nativertc::Sink for TermSink {
    fn event(&self, event: Value) {
        let _ = self.to.send(Message::Event(self.generation, event));
    }

    fn media(&self, kind: u8, _key: bool, _micros: u64, data: &[u8]) {
        // Sound isn't played here.
        if kind == nativertc::VIDEO {
            let _ = self.to.send(Message::Picture(self.generation, data.to_vec()));
        }
    }
}

/// Opens one screen or window: a peer, the host's answer, and the peer's id.
async fn open(host: &Host, entry: &Value, quality: &str, generation: u32, to: mpsc::Sender<Message>) -> Result<u32> {
    let servers = crate::ice_servers(host.id.clone()).await.ok().and_then(|v| v.get("iceServers").cloned());
    let opened = nativertc::open_with(host.id.clone(), servers, Arc::new(TermSink { generation, to })).await?;
    let id = opened["id"].as_u64().context("no connection id")? as u32;
    let body = json!({ "id": entry["id"], "kind": entry["kind"], "offer": opened["offer"], "quality": quality });
    let answer = match crate::call(host, "POST", "/api/session", Some(&body)).await {
        Ok(answer) => answer,
        Err(e) => {
            nativertc::rtc_close(id);
            return Err(clean(e));
        }
    };
    let sdp = answer["sdp"].as_str().context("the PC's answer had no description")?.to_string();
    nativertc::rtc_answer(id, sdp).await.map_err(clean)?;
    Ok(id)
}

// ── the terminal ───────────────────────────────────────────────────────────

/// Which drawing the terminal can show, from what it says about itself.
fn detect(env: impl Fn(&str) -> Option<String>) -> Graphics {
    let term = env("TERM").unwrap_or_default();
    let program = env("TERM_PROGRAM").unwrap_or_default();
    if env("KITTY_WINDOW_ID").is_some() || term.contains("kitty") || term.contains("ghostty") || matches!(program.as_str(), "WezTerm" | "ghostty")
    {
        return Graphics::Kitty;
    }
    // Windows Terminal has drawn Sixel since 1.22.
    if env("WT_SESSION").is_some() || term.starts_with("foot") || term.starts_with("mlterm") || term.contains("contour") {
        return Graphics::Sixel;
    }
    Graphics::Blocks
}

/// Puts the terminal back however the viewer ends.
struct Screen {
    graphics: Graphics,
}

impl Screen {
    fn enter(graphics: Graphics, mouse: bool) -> Result<Screen> {
        #[cfg(windows)]
        let _ = crossterm::ansi_support::supports_ansi();
        crossterm::terminal::enable_raw_mode()?;
        let mut out = std::io::stdout();
        crossterm::execute!(out, crossterm::terminal::EnterAlternateScreen, crossterm::cursor::Hide)?;
        if mouse {
            crossterm::execute!(out, crossterm::event::EnableMouseCapture)?;
        }
        Ok(Screen { graphics })
    }

    fn mouse(on: bool) {
        let mut out = std::io::stdout();
        let _ = if on {
            crossterm::execute!(out, crossterm::event::EnableMouseCapture)
        } else {
            crossterm::execute!(out, crossterm::event::DisableMouseCapture)
        };
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        if self.graphics == Graphics::Kitty {
            let _ = out.write_all(draw::KITTY_CLEAR.as_bytes());
        }
        let _ = crossterm::execute!(
            out,
            crossterm::event::DisableMouseCapture,
            crossterm::cursor::Show,
            crossterm::terminal::LeaveAlternateScreen
        );
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// The size of a character cell in pixels: as given, as the terminal says,
/// or a modest guess (too small only makes the picture smaller; too big
/// would push it off the screen).
fn cell_size(given: Option<(u16, u16)>) -> (u16, u16) {
    if let Some(cell) = given {
        return cell;
    }
    if let Ok(size) = crossterm::terminal::window_size()
        && size.width > 0
        && size.height > 0
        && size.columns > 0
        && size.rows > 0
    {
        return ((size.width / size.columns).max(1), (size.height / size.rows).max(1));
    }
    asked_cell_size().unwrap_or((8, 17))
}

/// Asks the terminal for its cell size (`CSI 16 t`, answered `CSI 6 ; h ; w t`).
/// Windows has no other way to tell; Windows Terminal answers. The answer
/// comes back as typed input, so it is read before anything else reads keys.
fn asked_cell_size() -> Option<(u16, u16)> {
    crossterm::terminal::enable_raw_mode().ok()?;
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b[16t");
    let _ = out.flush();
    let mut said = String::new();
    let until = Instant::now() + Duration::from_millis(400);
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        if !event::poll(left).unwrap_or(false) {
            break;
        }
        match event::read() {
            Ok(Event::Key(KeyEvent { code: KeyCode::Char(c), kind: KeyEventKind::Press, .. })) => {
                said.push(c);
                if c == 't' {
                    break;
                }
            }
            Ok(Event::Key(KeyEvent { code: KeyCode::Esc, kind: KeyEventKind::Press, .. })) => said.push('\u{1b}'),
            _ => {}
        }
    }
    let _ = crossterm::terminal::disable_raw_mode();
    parse_cell_answer(&said)
}

fn parse_cell_answer(said: &str) -> Option<(u16, u16)> {
    let body = said.split("[6;").nth(1)?.strip_suffix('t')?;
    let (h, w) = body.split_once(';')?;
    let (w, h): (u16, u16) = (w.parse().ok()?, h.parse().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// Where the picture sits, in cells and in drawn pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Place {
    column: u16,
    row: u16,
    fit: Fit,
    /// Drawn pixels in a cell (1×2 for half blocks).
    cell: (u16, u16),
}

/// Fits a `source`-sized picture into a `columns`×`rows` terminal, leaving
/// the bottom row for the status line.
fn place(graphics: Graphics, source: (usize, usize), columns: u16, rows: u16, cell: (u16, u16)) -> Place {
    let rows = rows.saturating_sub(1).max(1);
    let cell = if graphics == Graphics::Blocks { (1, 2) } else { cell };
    let space = (usize::from(columns) * usize::from(cell.0), usize::from(rows) * usize::from(cell.1));
    let mut fit = picture::fit(source, space, 1.0);
    // Start on a cell boundary, and (half blocks) a whole number of cells high.
    let column = (fit.left / usize::from(cell.0)) as u16;
    let row = (fit.top / usize::from(cell.1)) as u16;
    if graphics == Graphics::Blocks {
        fit.height -= fit.height % 2;
    }
    fit.left = usize::from(column) * usize::from(cell.0);
    fit.top = usize::from(row) * usize::from(cell.1);
    Place { column, row, fit, cell }
}

/// Where a mouse event in cell (column, row) lands on the picture, 0..1 across.
fn mouse_position(place: &Place, column: u16, row: u16) -> Option<(f64, f64)> {
    let px = (f64::from(column) + 0.5) * f64::from(place.cell.0) - place.fit.left as f64;
    let py = (f64::from(row) + 0.5) * f64::from(place.cell.1) - place.fit.top as f64;
    let (x, y) = (px / place.fit.width as f64, py / place.fit.height as f64);
    ((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)).then_some((x, y))
}

fn status_line(text: &str, columns: u16, rows: u16) -> String {
    let mut out = String::new();
    draw::goto(&mut out, 0, rows.saturating_sub(1));
    let shown: String = text.chars().take(usize::from(columns)).collect();
    let pad = usize::from(columns).saturating_sub(shown.chars().count());
    out.push_str("\x1b[0m\x1b[48;2;20;26;34m\x1b[38;2;231;236;241m");
    out.push_str(&shown);
    out.push_str(&" ".repeat(pad));
    out.push_str("\x1b[0m");
    out
}

fn help_box(columns: u16, rows: u16) -> String {
    let lines = [
        " owndesk-term ",
        "",
        "  q  quit                      r  redraw",
        "  c  control on / off          h  this help",
        "  n  next screen               p  previous screen",
        "  1-9  that screen or window",
        "",
        "  With control on, every key goes to the PC:",
        "  press Ctrl+] first for the keys above.",
        "",
        "  Any key to go back.",
    ];
    let width = 52u16.min(columns);
    let top = rows.saturating_sub(lines.len() as u16 + 2) / 2;
    let left = columns.saturating_sub(width) / 2;
    let mut out = String::from("\x1b[48;2;28;34;43m\x1b[38;2;231;236;241m");
    for (i, line) in lines.iter().enumerate() {
        draw::goto(&mut out, left, top + i as u16);
        let text: String = line.chars().take(usize::from(width)).collect();
        out.push_str(&text);
        out.push_str(&" ".repeat(usize::from(width).saturating_sub(text.chars().count())));
    }
    out.push_str("\x1b[0m");
    out
}

/// What the person asked for with a key (from view-only mode, or after Ctrl+]).
#[derive(Debug, PartialEq)]
enum Command {
    Quit,
    Control,
    Next,
    Previous,
    Pick(usize),
    Redraw,
    Help,
    None,
}

fn command(key: &KeyEvent) -> Command {
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => Command::Quit,
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Command::Quit,
        KeyCode::Char('c') => Command::Control,
        KeyCode::Char('n') | KeyCode::Right => Command::Next,
        KeyCode::Char('p') | KeyCode::Left => Command::Previous,
        KeyCode::Char(d @ '1'..='9') => Command::Pick(d as usize - '1' as usize),
        KeyCode::Char('r') => Command::Redraw,
        KeyCode::Char('h' | '?') => Command::Help,
        _ => Command::None,
    }
}

fn is_escape_key(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char(']') | KeyCode::Char('5'))
        || key.code == KeyCode::Char('\u{1d}')
}

async fn view(host: Host, options: Options) -> Result<()> {
    sign_in(&host).await?;
    let list = entries(&host).await?;
    if list.is_empty() {
        bail!("{} has nothing to show (no screens or windows)", host.name);
    }
    let mut index = if let Some(text) = &options.window {
        let t = text.to_lowercase();
        list.iter()
            .position(|e| e["title"].as_str().unwrap_or("").to_lowercase().contains(&t))
            .with_context(|| format!("no window's title contains \"{text}\" (see owndesk-term windows \"{}\")", host.name))?
    } else if let Some(n) = options.screen {
        if n == 0 || n > list.len() {
            bail!("there are {} to choose from; --screen counts from 1", list.len());
        }
        n - 1
    } else {
        0
    };
    let graphics = match options.graphics.as_deref() {
        Some("kitty") => Graphics::Kitty,
        Some("sixel") => Graphics::Sixel,
        Some("blocks") => Graphics::Blocks,
        _ => detect(|k| std::env::var(k).ok().filter(|v| !v.is_empty())),
    };
    let fps = options.fps.unwrap_or(match graphics {
        Graphics::Kitty => 15,
        Graphics::Sixel => 10,
        Graphics::Blocks => 20,
    });
    let quality = options.quality.clone().unwrap_or_else(|| "saver".into());
    let may_control = host.perms.control;
    let mut control = options.control && may_control;
    // Half blocks don't need the cell's size in pixels; asking costs a moment.
    let cell = if graphics == Graphics::Blocks { (1, 2) } else { cell_size(options.cell) };
    if std::env::var_os("OWNDESK_TERM_DEBUG").is_some() {
        eprintln!("graphics {graphics:?}, cell {}x{}, {fps} fps", cell.0, cell.1);
    }

    let handle = tokio::runtime::Handle::current();
    let (to, from) = mpsc::channel::<Message>();

    // The terminal's keys, mouse and size, read on a thread of their own.
    let stop = Arc::new(AtomicBool::new(false));
    {
        let (to, stop) = (to.clone(), Arc::clone(&stop));
        std::thread::spawn(move || {
            while !stop.load(Relaxed) {
                if !event::poll(Duration::from_millis(100)).unwrap_or(false) {
                    continue;
                }
                let sent = match event::read() {
                    Ok(Event::Key(key)) => to.send(Message::Key(key)),
                    Ok(Event::Mouse(mouse)) => to.send(Message::Mouse(mouse)),
                    Ok(Event::Resize(..)) => to.send(Message::Resized),
                    _ => Ok(()),
                };
                if sent.is_err() {
                    break;
                }
            }
        });
    }

    let name = host.name.clone();
    let result = std::thread::spawn(move || -> Result<String> {
        let _screen = Screen::enter(graphics, control)?;
        let mut stdout = std::io::stdout();
        let mut generation = 0u32;
        let mut peer: Option<u32> = None;
        let mut video = Video::new()?;
        let mut latest: Option<Planes> = None;
        let mut drawn_at = Instant::now() - Duration::from_secs(1);
        let mut fresh = false;
        let mut blocks = Blocks::default();
        let mut last_place: Option<Place> = None;
        let mut size = crossterm::terminal::size().unwrap_or((80, 24));
        let mut commanding = false;
        let mut helping = false;
        let mut note = String::from("connecting…");
        let mut frames = 0u32;
        let mut counted_at = Instant::now();
        let mut rate = 0u32;
        let mut paused_since: Option<Instant> = None;
        let mut last_move: Option<(f64, f64)> = None;
        let interval = Duration::from_millis(1000 / u64::from(fps));

        let connect = |index: usize, generation: &mut u32, peer: &mut Option<u32>| -> Result<()> {
            if let Some(id) = peer.take() {
                nativertc::rtc_close(id);
            }
            *generation += 1;
            let id = handle.block_on(open(&host, &list[index], &quality, *generation, to.clone()))?;
            *peer = Some(id);
            Ok(())
        };
        connect(index, &mut generation, &mut peer)?;
        let mut video_reset = true;

        let send = |peer: Option<u32>, message: &Value| {
            if let Some(id) = peer {
                let _ = nativertc::rtc_send(id, message.to_string());
            }
        };

        let outcome: Result<String> = loop {
            let wait = interval.saturating_sub(drawn_at.elapsed()).max(Duration::from_millis(5));
            let message = match from.recv_timeout(wait) {
                Ok(m) => Some(m),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break Ok("the connection ended".into()),
            };
            match message {
                Some(Message::Picture(g, data)) if g == generation => {
                    if video_reset {
                        video = Video::new()?;
                        video_reset = false;
                    }
                    match video.decode(&data) {
                        Ok(Some(planes)) => {
                            latest = Some(planes);
                            fresh = true;
                            frames += 1;
                        }
                        Ok(None) => {}
                        Err(_) => {
                            if let Some(id) = peer {
                                nativertc::rtc_key(id);
                            }
                        }
                    }
                }
                Some(Message::Event(g, event)) if g == generation => match event["e"].as_str() {
                    Some("state") => match event["s"].as_str() {
                        Some("connected") => {
                            paused_since = None;
                            note.clear();
                        }
                        Some("disconnected") => {
                            paused_since.get_or_insert_with(Instant::now);
                            note = "connection interrupted, reconnecting…".into();
                        }
                        Some("failed" | "closed") => break Ok("the connection to the PC ended".into()),
                        _ => {}
                    },
                    Some("shut") => break Ok("the PC ended the session".into()),
                    _ => {}
                },
                Some(Message::Picture(..) | Message::Event(..)) => {}
                Some(Message::Resized) => {
                    size = crossterm::terminal::size().unwrap_or(size);
                    last_place = None;
                    fresh = latest.is_some();
                }
                Some(Message::Key(key)) if key.kind != KeyEventKind::Release => {
                    if helping {
                        helping = false;
                        last_place = None;
                        fresh = latest.is_some();
                        continue;
                    }
                    if control && !commanding {
                        if is_escape_key(&key) {
                            commanding = true;
                        } else {
                            for m in keys::messages(key) {
                                send(peer, &m);
                            }
                        }
                    } else {
                        commanding = false;
                        match command(&key) {
                            Command::Quit => break Ok(String::new()),
                            Command::Control if may_control => {
                                control = !control;
                                Screen::mouse(control);
                            }
                            Command::Control => note = "this device may only view this PC".into(),
                            Command::Next | Command::Previous | Command::Pick(_) => {
                                let next = match command(&key) {
                                    Command::Next => (index + 1) % list.len(),
                                    Command::Previous => (index + list.len() - 1) % list.len(),
                                    Command::Pick(n) if n < list.len() => n,
                                    _ => index,
                                };
                                if next != index {
                                    index = next;
                                    note = "switching…".into();
                                    latest = None;
                                    video_reset = true;
                                    last_place = None;
                                    if let Err(e) = connect(index, &mut generation, &mut peer) {
                                        break Err(e);
                                    }
                                }
                            }
                            Command::Redraw => {
                                last_place = None;
                                fresh = latest.is_some();
                                if let Some(id) = peer {
                                    nativertc::rtc_key(id);
                                }
                            }
                            Command::Help => {
                                helping = true;
                                let _ = stdout.write_all(help_box(size.0, size.1).as_bytes());
                                let _ = stdout.flush();
                            }
                            Command::None => {}
                        }
                    }
                }
                Some(Message::Key(_)) => {}
                Some(Message::Mouse(mouse)) if control => {
                    let Some(place) = last_place else { continue };
                    let Some((x, y)) = mouse_position(&place, mouse.column, mouse.row) else { continue };
                    let button = |b: MouseButton| match b {
                        MouseButton::Left => 0,
                        MouseButton::Middle => 1,
                        MouseButton::Right => 2,
                    };
                    let message = match mouse.kind {
                        MouseEventKind::Down(b) => Some(json!({ "t": "md", "b": button(b), "x": x, "y": y })),
                        MouseEventKind::Up(b) => Some(json!({ "t": "mu", "b": button(b), "x": x, "y": y })),
                        MouseEventKind::Drag(_) | MouseEventKind::Moved if last_move != Some((x, y)) => {
                            last_move = Some((x, y));
                            Some(json!({ "t": "mm", "x": x, "y": y }))
                        }
                        MouseEventKind::ScrollUp => Some(json!({ "t": "wh", "dx": 0, "dy": -100, "x": x, "y": y })),
                        MouseEventKind::ScrollDown => Some(json!({ "t": "wh", "dx": 0, "dy": 100, "x": x, "y": y })),
                        MouseEventKind::ScrollLeft => Some(json!({ "t": "wh", "dx": -100, "dy": 0, "x": x, "y": y })),
                        MouseEventKind::ScrollRight => Some(json!({ "t": "wh", "dx": 100, "dy": 0, "x": x, "y": y })),
                        _ => None,
                    };
                    if let Some(m) = message {
                        if matches!(mouse.kind, MouseEventKind::Down(_)) {
                            send(peer, &json!({ "t": "mm", "x": x, "y": y }));
                        }
                        send(peer, &m);
                    }
                }
                Some(Message::Mouse(_)) => {}
                None => {}
            }
            if paused_since.is_some_and(|at| at.elapsed() > Duration::from_secs(20)) {
                break Ok("the connection to the PC was lost".into());
            }

            // Draw the newest picture when one is due.
            if counted_at.elapsed() >= Duration::from_secs(1) {
                rate = frames;
                frames = 0;
                counted_at = Instant::now();
            }
            if helping || drawn_at.elapsed() < interval {
                continue;
            }
            let mut out = String::new();
            if fresh && let Some(planes) = &latest {
                let place = place(graphics, (planes.width, planes.height), size.0, size.1, cell);
                if last_place != Some(place) {
                    out.push_str("\x1b[0m\x1b[2J");
                    blocks.reset();
                    last_place = Some(place);
                }
                let rgb: Rgb = planes.scale(place.fit.width, place.fit.height);
                out.push_str(&match graphics {
                    Graphics::Kitty => draw::kitty(&rgb, place.column, place.row),
                    Graphics::Sixel => draw::sixel(&rgb, place.column, place.row),
                    Graphics::Blocks => blocks.draw(&rgb, place.column, place.row),
                });
                fresh = false;
            }
            let what = list[index]["title"].as_str().unwrap_or("");
            let mode = if control {
                if commanding { "Ctrl+] … q quit · c view only · n next · h help" } else { "control · Ctrl+] for this program's keys" }
            } else if may_control {
                "view only · c control · n next · q quit · h help"
            } else {
                "view only · n next · q quit · h help"
            };
            let source = latest.as_ref().map(|p| format!(" · {}×{} · {rate} fps", p.width, p.height)).unwrap_or_default();
            let extra = if note.is_empty() { String::new() } else { format!(" · {note}") };
            out.push_str(&status_line(&format!(" ● {name} · {what}{source} · {mode}{extra}"), size.0, size.1));
            let _ = stdout.write_all(out.as_bytes());
            let _ = stdout.flush();
            drawn_at = Instant::now();
        };
        if let Some(id) = peer {
            nativertc::rtc_close(id);
        }
        outcome
    })
    .join()
    .map_err(|_| anyhow!("the viewer stopped unexpectedly"));
    stop.store(true, Relaxed);
    let ended = result??;
    if !ended.is_empty() {
        eprintln!("{ended}.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn the_terminal_is_recognised() {
        assert_eq!(detect(env(&[("KITTY_WINDOW_ID", "1")])), Graphics::Kitty);
        assert_eq!(detect(env(&[("TERM_PROGRAM", "WezTerm")])), Graphics::Kitty);
        assert_eq!(detect(env(&[("WT_SESSION", "abc")])), Graphics::Sixel);
        assert_eq!(detect(env(&[("TERM", "foot")])), Graphics::Sixel);
        assert_eq!(detect(env(&[("TERM", "xterm-256color")])), Graphics::Blocks);
    }

    #[test]
    fn options_are_read() {
        let o = parse(["BUDGET-PC", "--screen", "2", "--control", "--graphics", "blocks"].map(String::from).to_vec()).unwrap();
        assert_eq!(o.words, ["BUDGET-PC"]);
        assert_eq!(o.screen, Some(2));
        assert!(o.control);
        assert!(parse(vec!["--quality".into(), "ultra".into()]).is_err());
        assert!(parse(vec!["--nope".into()]).is_err());
        assert_eq!(parse(vec!["x".into(), "--cell".into(), "9x19".into()]).unwrap().cell, Some((9, 19)));
    }

    #[test]
    fn the_picture_is_placed_on_cells_above_the_status_line() {
        // 100×31 cells of 10×20 pixels: 1000×600 for the picture.
        let p = place(Graphics::Sixel, (1920, 1080), 100, 31, (10, 20));
        assert_eq!((p.fit.width, p.fit.height), (1000, 562));
        assert_eq!(p.column, 0);
        assert_eq!(p.row, 0, "19 pixels of margin is less than a cell");
        let b = place(Graphics::Blocks, (1920, 1080), 100, 31, (10, 20));
        assert_eq!(b.fit.width, 100);
        assert_eq!(b.fit.height % 2, 0, "whole cells");
        assert!(b.fit.height <= 60);
    }

    #[test]
    fn the_mouse_lands_where_it_points() {
        let p = place(Graphics::Blocks, (1000, 500), 100, 51, (10, 20));
        let (x, y) = mouse_position(&p, 0, p.row).unwrap();
        assert!(x < 0.01 && y < 0.05);
        let (x, _) = mouse_position(&p, 99, p.row).unwrap();
        assert!(x > 0.99);
        assert!(mouse_position(&p, 0, 50).is_none(), "the status line isn't the picture");
    }

    #[test]
    fn the_cell_size_answer_is_read() {
        assert_eq!(parse_cell_answer("\u{1b}[6;24;11t"), Some((11, 24)));
        assert_eq!(parse_cell_answer("[6;0;11t"), None);
        assert_eq!(parse_cell_answer("nothing"), None);
    }

    #[test]
    fn commands_and_the_way_back() {
        let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        assert_eq!(command(&k('q')), Command::Quit);
        assert_eq!(command(&k('3')), Command::Pick(2));
        assert_eq!(command(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)), Command::Quit);
        assert!(is_escape_key(&KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL)));
        assert!(!is_escape_key(&k(']')));
    }
}
