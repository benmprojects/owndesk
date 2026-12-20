//! Captures the console desktop with DXGI Desktop Duplication and encodes it to
//! H.264. Unlike the per-window capture, this keeps working when the PC is
//! locked, because it follows whichever desktop currently has input — the
//! normal desktop when signed in, the secure sign-in desktop when locked.
//!
//! A session streams either one monitor or all of them, laid out the way they
//! are arranged in Windows (see `Screen`). DXGI duplicates one monitor at a
//! time, so "all" duplicates each one and puts their images side by side.
//!
//! Crossing to the secure desktop only works when this runs as LocalSystem in
//! the console session; `service.rs` arranges that. In an ordinary signed-in
//! session it captures the normal desktop, which is how it is tested.
//!
//! The matching input path is in `input.rs` (`spawn_desktop_worker`): the
//! viewer's live keystrokes are injected into the current input desktop, so a
//! person at the viewer can type their own password at the sign-in screen. No
//! password is ever stored, captured, or replayed by this program.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use bytes::Bytes;
use tokio::sync::mpsc;
use windows::Win32::Foundation::{HMODULE, HANDLE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter,
    IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, GetUserObjectInformationW, OpenInputDesktop,
    SetThreadDesktop, HDESK, UOI_NAME,
};
use windows::core::Interface;

/// GENERIC_ALL, as a desktop access mask (mapped to full desktop rights).
const DESKTOP_GENERIC_ALL: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x1000_0000);

use crate::capture::{EncodedFrame, Pipeline, PipelineThread};
use crate::encoder::{self, VideoEncoder};
use crate::quality::{Pace, Quality};

const KEYFRAME_INTERVAL: Duration = Duration::from_secs(10);
const KEYFRAME_MIN_SPACING: Duration = Duration::from_millis(500);

/// The largest picture handed to the encoder. GPU H.264 encoders stop at 4096
/// pixels wide, and several monitors side by side are often wider than that,
/// so a bigger picture is scaled down to fit.
const MAX_WIDTH: usize = 3840;
const MAX_HEIGHT: usize = 2160;

/// Appends a line to `%ProgramData%\owndesk\helper.log`. The helper runs as a
/// background process (no console), so this is how its capture/input paths say
/// what they were doing — used to pin down a crash on the secure desktop.
pub(crate) fn hlog(msg: &str) {
    use std::io::Write;
    let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_string());
    // Never create the folder here: whoever creates it owns it, and this can
    // run as an ordinary user. `store::data_dir` makes it, closed.
    let dir = std::path::Path::new(&base).join("owndesk");
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("helper.log")) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let _ = writeln!(file, "[{now}] {msg}");
    }
}

/// Which part of the desktop a session streams.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Screen {
    /// One monitor, by its position in `monitors()` (left to right).
    Monitor(usize),
    /// Every monitor, laid out the way they are arranged in Windows.
    All,
}

/// A rectangle on the virtual desktop, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    fn right(self) -> i32 {
        self.left + self.width
    }

    fn bottom(self) -> i32 {
        self.top + self.height
    }

    /// The smallest rectangle containing both.
    pub fn union(self, other: Rect) -> Rect {
        let left = self.left.min(other.left);
        let top = self.top.min(other.top);
        Rect {
            left,
            top,
            width: self.right().max(other.right()) - left,
            height: self.bottom().max(other.bottom()) - top,
        }
    }
}

/// The part of the desktop the picture currently shows. The capture thread
/// sets it and the input worker reads it, so a click at a point in the picture
/// lands on that point of the right monitor.
pub type SharedRect = Arc<Mutex<Option<Rect>>>;

/// A monitor that can be streamed.
#[derive(Clone, Debug)]
pub struct Monitor {
    /// The Windows device name, e.g. `\\.\DISPLAY2`.
    pub name: String,
    pub rect: Rect,
    /// The main display (the one at the desktop origin).
    pub primary: bool,
}

/// The monitors that can be streamed, left to right. Position `i` in this list
/// is `Screen::Monitor(i)`.
pub fn monitors() -> Result<Vec<Monitor>> {
    let (_device, _context, adapter) = create_device()?;
    Ok(attached_outputs(&adapter).into_iter().map(|(_, monitor)| monitor).collect())
}

/// Starts capturing `screen` and returns a channel of encoded frames. Set
/// `keyframe` to true at any time to make the next frame a keyframe. The
/// desktop area being shown is kept up to date in `shown`. Dropping the
/// pipeline stops the thread.
pub fn start(
    screen: Screen,
    quality: Quality,
    keyframe: Arc<AtomicBool>,
    shown: SharedRect,
) -> Result<(Pipeline, mpsc::Receiver<EncodedFrame>)> {
    let (pipeline, thread) = Pipeline::new(quality);
    let (tx, rx) = mpsc::channel::<EncodedFrame>(4);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

    std::thread::Builder::new()
        .name("owndesk-desktop".into())
        .spawn(move || run(screen, quality, thread, keyframe, shown, tx, ready_tx))?;

    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| anyhow!("desktop capture did not start in time"))??;
    Ok((pipeline, rx))
}

/// The name of the desktop currently receiving input (e.g. "Default", or
/// "Winlogon" when the PC is locked), and a handle attached to it.
struct AttachedDesktop {
    handle: HDESK,
    name: String,
}

impl Drop for AttachedDesktop {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseDesktop(self.handle);
        }
    }
}

/// Opens the current input desktop and reads its name.
fn open_input_desktop() -> Result<AttachedDesktop> {
    unsafe {
        let handle = OpenInputDesktop(Default::default(), true, DESKTOP_GENERIC_ALL)?;
        let mut buffer = [0u16; 256];
        let mut needed = 0u32;
        let name = match GetUserObjectInformationW(
            HANDLE(handle.0),
            UOI_NAME,
            Some(buffer.as_mut_ptr() as *mut _),
            (buffer.len() * 2) as u32,
            Some(&mut needed),
        ) {
            Ok(()) => {
                let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
                String::from_utf16_lossy(&buffer[..end])
            }
            Err(_) => String::new(),
        };
        Ok(AttachedDesktop { handle, name })
    }
}

/// Creates a Direct3D device, trying a real GPU first and then the software
/// (WARP) renderer. Returns the device, its context and its display adapter.
fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext, IDXGIAdapter)> {
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut created = Err(anyhow!("no Direct3D device"));
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            match D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            ) {
                Ok(()) => {
                    created = Ok(());
                    break;
                }
                Err(e) => created = Err(anyhow!("Direct3D device: {e}")),
            }
        }
        created?;
        let device = device.ok_or_else(|| anyhow!("no Direct3D device returned"))?;
        let context = context.ok_or_else(|| anyhow!("no Direct3D context returned"))?;
        let dxgi_device: IDXGIDevice = device.cast()?;
        let adapter: IDXGIAdapter = dxgi_device.GetParent()?;
        Ok((device, context, adapter))
    }
}

/// The adapter's monitors that are part of the desktop, left to right (then
/// top to bottom), each with the output to duplicate it from. A monitor that
/// is plugged in but switched off in Windows is not part of the desktop and
/// is left out.
fn attached_outputs(adapter: &IDXGIAdapter) -> Vec<(IDXGIOutput1, Monitor)> {
    let mut found = Vec::new();
    for index in 0u32.. {
        let Ok(output) = (unsafe { adapter.EnumOutputs(index) }) else { break };
        let Ok(desc) = (unsafe { output.GetDesc() }) else { continue };
        if !desc.AttachedToDesktop.as_bool() {
            continue;
        }
        let Ok(output1) = output.cast::<IDXGIOutput1>() else { continue };
        let r = desc.DesktopCoordinates;
        let rect = Rect { left: r.left, top: r.top, width: r.right - r.left, height: r.bottom - r.top };
        if rect.width <= 0 || rect.height <= 0 {
            continue;
        }
        let end = desc.DeviceName.iter().position(|&c| c == 0).unwrap_or(desc.DeviceName.len());
        let monitor = Monitor {
            name: String::from_utf16_lossy(&desc.DeviceName[..end]),
            rect,
            primary: rect.left == 0 && rect.top == 0,
        };
        found.push((output1, monitor));
    }
    found.sort_by_key(|(_, monitor)| (monitor.rect.left, monitor.rect.top));
    found
}

/// One duplicated monitor and its latest image.
struct OutputCapture {
    duplication: IDXGIOutputDuplication,
    /// Where this monitor sits on the desktop.
    rect: Rect,
    /// A CPU-readable texture to copy frames into, and the size and format
    /// it was made for.
    staging: Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)>,
    /// The monitor's latest full image, tight BGRA rows of `size.0` pixels.
    image: Vec<u8>,
    size: (usize, usize),
    /// Whether a frame in a format other than BGRA has been logged yet.
    told_format: bool,
}

impl OutputCapture {
    /// Copies the monitor's next image into `image` if the desktop changed
    /// within `timeout`. Returns whether it did.
    unsafe fn grab(&mut self, device: &ID3D11Device, context: &ID3D11DeviceContext, timeout: Duration) -> Result<bool> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            match self.duplication.AcquireNextFrame(timeout.as_millis() as u32, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    hlog("grab: AcquireNextFrame ACCESS_LOST");
                    bail!("desktop access lost");
                }
                Err(e) => {
                    hlog(&format!("grab: AcquireNextFrame failed: {e}"));
                    bail!("AcquireNextFrame failed: {e}");
                }
            }
            // A zero present time means only the mouse pointer moved. The
            // pointer is not part of the image, so there is nothing to copy.
            let result = if info.LastPresentTime == 0 && self.size != (0, 0) {
                Ok(false)
            } else {
                self.copy(device, context, resource)
            };
            // Always release the frame, even if copying it fails.
            let _ = self.duplication.ReleaseFrame();
            result
        }
    }

    unsafe fn copy(&mut self, device: &ID3D11Device, context: &ID3D11DeviceContext, resource: Option<IDXGIResource>) -> Result<bool> {
        unsafe {
            let resource = resource.ok_or_else(|| anyhow!("no desktop surface"))?;
            let frame: ID3D11Texture2D = resource.cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            frame.GetDesc(&mut desc);

            // On a monitor with advanced colour (a 16-bit floating point
            // desktop), the first frame of a new duplication can be an empty
            // picture in that 16-bit format; the real frames after it are
            // BGRA. Only BGRA is read as BGRA. (Copying the empty frame used
            // to set the staging texture up for the 16-bit format, every
            // later BGRA frame then failed to copy into it, and the monitor
            // stayed black.)
            if !is_bgra(desc.Format) {
                if !std::mem::replace(&mut self.told_format, true) {
                    hlog(&format!("capture: skipping frames of {:?} in format {:?}", self.rect, desc.Format));
                }
                return Ok(false);
            }

            // A CPU-readable copy of the frame, rebuilt when the size or the
            // format changes.
            let need_new = self
                .staging
                .as_ref()
                .is_none_or(|(_, w, h, f)| (*w, *h, *f) != (desc.Width, desc.Height, desc.Format));
            if need_new {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    MipLevels: 1,
                    ArraySize: 1,
                    ..desc
                };
                let mut texture: Option<ID3D11Texture2D> = None;
                device.CreateTexture2D(&staging_desc, None, Some(&mut texture))?;
                self.staging = Some((texture.unwrap(), desc.Width, desc.Height, desc.Format));
            }
            let (staging, ..) = self.staging.as_ref().unwrap();

            context.CopyResource(staging, &frame);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;

            let width = desc.Width as usize;
            let height = desc.Height as usize;
            let pitch = mapped.RowPitch as usize;
            // Guard the raw copy: a bad map (null pointer, or a pitch too small
            // for the row) would otherwise read/write out of bounds and crash
            // the whole helper. Skip the frame instead.
            if mapped.pData.is_null() || pitch < width * 4 || width == 0 || height == 0 {
                hlog(&format!("copy: bad map (pData null={}, pitch={pitch}, w={width}, h={height}); skipping", mapped.pData.is_null()));
                context.Unmap(staging, 0);
                return Ok(false);
            }
            self.image.resize(width * height * 4, 0);
            let source = mapped.pData as *const u8;
            for row in 0..height {
                std::ptr::copy_nonoverlapping(
                    source.add(row * pitch),
                    self.image.as_mut_ptr().add(row * width * 4),
                    width * 4,
                );
            }
            context.Unmap(staging, 0);
            self.size = (width, height);
            Ok(true)
        }
    }
}

/// Holds the Direct3D device and the duplication of the chosen monitor(s).
struct Duplication {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    outputs: Vec<OutputCapture>,
    /// The desktop area the picture covers: all of `outputs` together.
    bounds: Rect,
    /// True until the first picture is built, so leftovers from an earlier
    /// layout are cleared from the gaps between monitors.
    fresh: bool,
}

impl Duplication {
    fn create(screen: Screen) -> Result<Self> {
        let (device, context, adapter) = create_device()?;
        let mut attached = attached_outputs(&adapter);
        if attached.is_empty() {
            bail!("no monitor is attached to the desktop");
        }
        if let Screen::Monitor(index) = screen {
            // A monitor that has since been switched off falls back to the first.
            let index = if index < attached.len() { index } else { 0 };
            attached = vec![attached.swap_remove(index)];
        }
        let mut outputs = Vec::with_capacity(attached.len());
        for (output, monitor) in attached {
            let duplication = unsafe { output.DuplicateOutput(&device) }
                .map_err(|e| anyhow!("could not duplicate {}: {e}", monitor.name))?;
            // Duplication hands over a picture only when something on the
            // monitor changes, and the first one can be empty (see `copy`),
            // so a still monitor could stay blank. Start from a snapshot,
            // which also has Windows send duplication a real frame at once.
            let (image, size) = match unsafe { snapshot(monitor.rect) } {
                Some(image) => (image, (monitor.rect.width as usize, monitor.rect.height as usize)),
                None => {
                    hlog(&format!("capture: no starting snapshot of {}", monitor.name));
                    (Vec::new(), (0, 0))
                }
            };
            outputs.push(OutputCapture {
                duplication,
                rect: monitor.rect,
                staging: None,
                image,
                size,
                told_format: false,
            });
        }
        let bounds = outputs.iter().map(|o| o.rect).reduce(Rect::union).unwrap_or_default();
        Ok(Self { device, context, outputs, bounds, fresh: true })
    }

    /// Refreshes each monitor's image. Waits up to `timeout` for the first
    /// monitor to change and only checks the others, so streaming several
    /// monitors doesn't multiply the frame time. Returns whether any changed.
    unsafe fn grab(&mut self, timeout: Duration) -> Result<bool> {
        let mut changed = false;
        for (i, output) in self.outputs.iter_mut().enumerate() {
            let wait = if i == 0 { timeout } else { Duration::ZERO };
            if unsafe { output.grab(&self.device, &self.context, wait) }? {
                changed = true;
            }
        }
        Ok(changed)
    }
}

/// Whether frames in `format` are read as 8-bit BGRA.
fn is_bgra(format: DXGI_FORMAT) -> bool {
    format == DXGI_FORMAT_B8G8R8A8_UNORM || format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
}

/// What `rect` of the desktop shows right now, as tight BGRA rows, read with
/// GDI from the desktop this thread is on (see `run`).
unsafe fn snapshot(rect: Rect) -> Option<Vec<u8>> {
    let (width, height) = (rect.width as usize, rect.height as usize);
    if width == 0 || height == 0 {
        return None;
    }
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return None;
        }
        let memory = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: rect.width,
                biHeight: -rect.height, // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut out = None;
        if !memory.is_invalid()
            && let Ok(bitmap) = CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        {
            let previous = SelectObject(memory, HGDIOBJ(bitmap.0));
            let copied = BitBlt(memory, 0, 0, rect.width, rect.height, Some(screen), rect.left, rect.top, SRCCOPY | CAPTUREBLT);
            if copied.is_ok() && !bits.is_null() {
                let mut image = std::slice::from_raw_parts(bits as *const u8, width * height * 4).to_vec();
                opaque(&mut image);
                out = Some(image);
            }
            SelectObject(memory, previous);
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
        }
        if !memory.is_invalid() {
            let _ = DeleteDC(memory);
        }
        ReleaseDC(None, screen);
        out
    }
}

/// GDI leaves the alpha byte at zero; duplication's pictures are opaque.
fn opaque(bgra: &mut [u8]) {
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
}

/// How big the picture for a `width`×`height` desktop area will be: its own
/// size, or scaled down to fit `MAX_WIDTH`×`MAX_HEIGHT`. Both are even, which
/// the encoder needs.
fn picture_size(width: usize, height: usize) -> (usize, usize) {
    let scale = (MAX_WIDTH as f64 / width as f64).min(MAX_HEIGHT as f64 / height as f64).min(1.0);
    let w = (((width as f64 * scale).round() as usize).min(MAX_WIDTH) & !1).max(2);
    let h = (((height as f64 * scale).round() as usize).min(MAX_HEIGHT) & !1).max(2);
    (w, h)
}

/// Copies each monitor image into `canvas` (`canvas_w` pixels wide) at its
/// place on the desktop, relative to `bounds`. Anything past the canvas edge
/// is cut off, so an image that doesn't match its rectangle can't overflow.
fn blit(images: &[(Rect, (usize, usize), &[u8])], bounds: Rect, canvas: &mut [u8], canvas_w: usize, canvas_h: usize) {
    for &(rect, (w, h), image) in images {
        if w == 0 || h == 0 || image.len() < w * h * 4 {
            continue; // nothing captured from this monitor yet: leave it black
        }
        let dx = (rect.left - bounds.left).max(0) as usize;
        let dy = (rect.top - bounds.top).max(0) as usize;
        if dx >= canvas_w || dy >= canvas_h {
            continue;
        }
        let copy_w = w.min(canvas_w - dx);
        let copy_h = h.min(canvas_h - dy);
        for row in 0..copy_h {
            let src = &image[row * w * 4..row * w * 4 + copy_w * 4];
            let start = ((dy + row) * canvas_w + dx) * 4;
            canvas[start..start + copy_w * 4].copy_from_slice(src);
        }
    }
}

/// Resizes a tight BGRA image with bilinear filtering.
fn scale_bgra(src: &[u8], sw: usize, sh: usize, dst: &mut Vec<u8>, dw: usize, dh: usize) {
    dst.resize(dw * dh * 4, 0);
    // For each output column: the left source column and the weight (0..=256)
    // of the one to its right.
    let columns: Vec<(usize, usize, u32)> = (0..dw)
        .map(|x| {
            let fx = ((x as f64 + 0.5) * sw as f64 / dw as f64 - 0.5).max(0.0);
            let x0 = (fx as usize).min(sw - 1);
            let x1 = (x0 + 1).min(sw - 1);
            (x0 * 4, x1 * 4, (((fx - x0 as f64) * 256.0) as u32).min(256))
        })
        .collect();
    for y in 0..dh {
        let fy = ((y as f64 + 0.5) * sh as f64 / dh as f64 - 0.5).max(0.0);
        let y0 = (fy as usize).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        let wy = (((fy - y0 as f64) * 256.0) as u32).min(256);
        let top = &src[y0 * sw * 4..(y0 + 1) * sw * 4];
        let bottom = &src[y1 * sw * 4..(y1 + 1) * sw * 4];
        let out = &mut dst[y * dw * 4..(y + 1) * dw * 4];
        for (pixel, &(x0, x1, wx)) in out.chunks_exact_mut(4).zip(&columns) {
            for c in 0..4 {
                let upper = top[x0 + c] as u32 * (256 - wx) + top[x1 + c] as u32 * wx;
                let lower = bottom[x0 + c] as u32 * (256 - wx) + bottom[x1 + c] as u32 * wx;
                pixel[c] = ((upper * (256 - wy) + lower * wy + (1 << 15)) >> 16) as u8;
            }
        }
    }
}

/// Builds the picture to encode from the monitors' latest images, into `bgra`,
/// and returns its size. One monitor that already fits the encoder is handed
/// over as is; otherwise the monitors are laid out on `canvas` and scaled.
fn compose(dup: &mut Duplication, canvas: &mut Vec<u8>, bgra: &mut Vec<u8>) -> Option<(usize, usize)> {
    let bounds = dup.bounds;
    let (bw, bh) = (bounds.width.max(0) as usize, bounds.height.max(0) as usize);
    if bw < 2 || bh < 2 || dup.outputs.iter().all(|o| o.size == (0, 0)) {
        return None; // nothing captured yet: don't send a black picture
    }
    let (pw, ph) = picture_size(bw, bh);
    let scaled = (pw, ph) != (bw & !1, bh & !1);

    if dup.outputs.len() == 1 && !scaled {
        let output = &mut dup.outputs[0];
        let (w, h) = output.size;
        if w > 0 && h > 0 && w % 2 == 0 && h % 2 == 0 {
            // Swap rather than copy: the next grab overwrites the whole image.
            std::mem::swap(&mut output.image, bgra);
            return Some((w, h));
        }
    }

    let (cw, ch) = (bw & !1, bh & !1);
    let target = if scaled { &mut *canvas } else { &mut *bgra };
    if std::mem::take(&mut dup.fresh) || target.len() != cw * ch * 4 {
        target.clear();
        target.resize(cw * ch * 4, 0); // black where no monitor covers
    }
    let images: Vec<(Rect, (usize, usize), &[u8])> =
        dup.outputs.iter().map(|o| (o.rect, o.size, o.image.as_slice())).collect();
    blit(&images, bounds, target, cw, ch);
    if scaled {
        scale_bgra(canvas, cw, ch, bgra, pw, ph);
        Some((pw, ph))
    } else {
        Some((cw, ch))
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    screen: Screen,
    quality: Quality,
    thread: PipelineThread,
    keyframe_requested: Arc<AtomicBool>,
    shown: SharedRect,
    tx: mpsc::Sender<EncodedFrame>,
    ready: std::sync::mpsc::Sender<Result<()>>,
) {
    encoder::init_thread();
    let stop = Arc::clone(&thread.stop);

    // Attach to the input desktop up front, so the first duplication is of the
    // right desktop and we fail early if that is not possible.
    let mut desktop = match open_input_desktop() {
        Ok(desktop) => unsafe {
            let _ = SetThreadDesktop(desktop.handle);
            desktop
        },
        Err(e) => {
            let _ = ready.send(Err(anyhow!("could not reach the input desktop: {e}")));
            return;
        }
    };
    let _ = ready.send(Ok(()));

    let allow_hardware = !std::env::var("OWNDESK_ENCODER").is_ok_and(|v| v.eq_ignore_ascii_case("software"));

    // The frame rate asked for, and the one this PC keeps up with (it may
    // come down from 60; see `Pace`).
    let mut wanted_fps = quality.fps();
    let mut pace = Pace::new(wanted_fps);
    let mut interval = pace.interval();
    let mut next_tick = Instant::now();
    let mut duplication: Option<Duplication> = None;
    let mut encoder: Option<VideoEncoder> = None;
    let mut canvas: Vec<u8> = Vec::new();
    let mut bgra: Vec<u8> = Vec::new();
    let (mut width, mut height) = (0usize, 0usize);
    // So the first frame of a new encoder can be a keyframe straight away.
    let mut last_keyframe = Instant::now() - KEYFRAME_MIN_SPACING;
    let mut want_keyframe = false;

    while !stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        if next_tick > now {
            std::thread::sleep(next_tick - now);
        } else if now - next_tick > interval * 4 {
            next_tick = now;
        }
        next_tick += interval;

        // Follow the input desktop. When it switches (lock, unlock, UAC), the
        // old duplication is no longer valid and must be rebuilt.
        if let Ok(current) = open_input_desktop() {
            if current.name != desktop.name {
                hlog(&format!("capture: input desktop '{}' -> '{}'; dropping duplication", desktop.name, current.name));
                // Drop the old duplication (built on the previous desktop) BEFORE
                // moving this thread, so its D3D objects are released while the
                // thread is still associated with the desktop that created them.
                duplication = None;
                unsafe {
                    let set = SetThreadDesktop(current.handle);
                    hlog(&format!("capture: SetThreadDesktop('{}') = {set:?}", current.name));
                }
                desktop = current;
                want_keyframe = true;
            }
        }

        if duplication.is_none() {
            match Duplication::create(screen) {
                Ok(new) => {
                    hlog(&format!("capture: duplicating {} monitor(s) for {screen:?}, area {:?}", new.outputs.len(), new.bounds));
                    if let Ok(mut area) = shown.lock() {
                        *area = Some(new.bounds);
                    }
                    duplication = Some(new);
                }
                Err(e) => {
                    hlog(&format!("capture: duplication create failed: {e}"));
                    continue; // transient during a desktop switch; retry next tick
                }
            }
            // The encoder depends only on the frame size (handled below), not on
            // the duplication, so it is kept across a desktop switch.
            want_keyframe = true;
        }
        let dup = duplication.as_mut().unwrap();

        // Wait for a change until the next frame is due, no longer: waiting a
        // whole frame time from here would send frames late, more so at 60.
        let wait = next_tick.saturating_duration_since(Instant::now());
        let changed = match unsafe { dup.grab(wait) } {
            Ok(changed) => changed,
            Err(_) => {
                duplication = None; // access lost: rebuild next tick
                continue;
            }
        };
        let work = Instant::now();
        // No change this tick: resend the last picture.
        if changed || width == 0 {
            if let Some((w, h)) = compose(dup, &mut canvas, &mut bgra) {
                width = w;
                height = h;
            }
        }
        if width == 0 || bgra.len() < width * height * 4 {
            continue;
        }

        if encoder.as_ref().is_none_or(|e| e.size() != (width, height)) {
            drop(encoder.take()); // release the old GPU encoder before opening another
            match VideoEncoder::new(width, height, wanted_fps, quality.bitrate_bps(), allow_hardware) {
                Ok(new) => {
                    pace = Pace::new(new.fps());
                    interval = pace.interval();
                    thread.running_at(&pace);
                    encoder = Some(new);
                }
                Err(e) => {
                    eprintln!("could not create an encoder: {e:#}");
                    break;
                }
            }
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

        let data = match active.encode(&bgra[..width * height * 4], changed, keyframe) {
            Ok(data) => data,
            Err(e) => {
                eprintln!("encode error: {e:#}");
                want_keyframe = true;
                continue;
            }
        };
        if active.fps() != pace.fps() {
            // The graphics card encoder failed and the processor's took over,
            // which runs at 30 at most.
            wanted_fps = active.fps();
            pace = Pace::new(wanted_fps);
            interval = pace.interval();
            thread.running_at(&pace);
        }
        if pace.record(work.elapsed()) {
            // This PC can't keep up: build the encoder again for the lower rate.
            hlog(&format!("capture: {wanted_fps} frames a second don't fit here; going down to {}", pace.fps()));
            wanted_fps = pace.fps();
            interval = pace.interval();
            thread.running_at(&pace);
            encoder = None;
        }
        if data.is_empty() {
            continue;
        }
        match tx.try_send(EncodedFrame { data: Bytes::from(data), duration: interval }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => want_keyframe = true,
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: usize, h: usize, bgra: [u8; 4]) -> Vec<u8> {
        bgra.iter().copied().cycle().take(w * h * 4).collect()
    }

    fn pixel(image: &[u8], width: usize, x: usize, y: usize) -> [u8; 4] {
        let i = (y * width + x) * 4;
        [image[i], image[i + 1], image[i + 2], image[i + 3]]
    }

    #[test]
    fn only_bgra_frames_are_read() {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;
        assert!(is_bgra(DXGI_FORMAT_B8G8R8A8_UNORM));
        assert!(is_bgra(DXGI_FORMAT_B8G8R8A8_UNORM_SRGB));
        assert!(!is_bgra(DXGI_FORMAT_R16G16B16A16_FLOAT));
    }

    #[test]
    fn snapshots_are_made_opaque() {
        let mut image = vec![10, 20, 30, 0, 40, 50, 60, 0];
        opaque(&mut image);
        assert_eq!(image, vec![10, 20, 30, 255, 40, 50, 60, 255]);
    }

    #[test]
    fn a_snapshot_covers_the_whole_area() {
        // Where there is no desktop to read (a build machine) there is no
        // snapshot; where there is, it must be the whole area, opaque.
        let area = Rect { left: 0, top: 0, width: 6, height: 4 };
        if let Some(image) = unsafe { snapshot(area) } {
            assert_eq!(image.len(), 6 * 4 * 4);
            assert!(image.chunks_exact(4).all(|p| p[3] == 255));
        }
        assert!(unsafe { snapshot(Rect { width: 0, ..area }) }.is_none());
    }

    #[test]
    fn union_covers_both_monitors() {
        // A 2560-wide monitor to the left of the 3440-wide main one, lower down.
        let left = Rect { left: -2560, top: 100, width: 2560, height: 1440 };
        let main = Rect { left: 0, top: 0, width: 3440, height: 1440 };
        assert_eq!(left.union(main), Rect { left: -2560, top: 0, width: 6000, height: 1540 });
    }

    #[test]
    fn monitors_land_where_they_sit_and_gaps_stay_black() {
        let left = Rect { left: -4, top: 1, width: 4, height: 2 };
        let main = Rect { left: 0, top: 0, width: 6, height: 2 };
        let bounds = left.union(main); // 10×3
        let red = solid(4, 2, [0, 0, 255, 255]);
        let blue = solid(6, 2, [255, 0, 0, 255]);
        let mut canvas = vec![0u8; 10 * 3 * 4];
        blit(&[(left, (4, 2), &red), (main, (6, 2), &blue)], bounds, &mut canvas, 10, 3);

        assert_eq!(pixel(&canvas, 10, 0, 0), [0, 0, 0, 0], "gap above the lower left monitor");
        assert_eq!(pixel(&canvas, 10, 0, 1), [0, 0, 255, 255]);
        assert_eq!(pixel(&canvas, 10, 3, 2), [0, 0, 255, 255]);
        assert_eq!(pixel(&canvas, 10, 4, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(&canvas, 10, 9, 1), [255, 0, 0, 255]);
        assert_eq!(pixel(&canvas, 10, 9, 2), [0, 0, 0, 0], "gap below the shorter main monitor");
    }

    #[test]
    fn oversized_image_is_clipped_not_overflowed() {
        let rect = Rect { left: 0, top: 0, width: 4, height: 2 };
        let big = solid(8, 4, [1, 2, 3, 4]); // e.g. a rotated monitor's frame
        let mut canvas = vec![0u8; 4 * 2 * 4];
        blit(&[(rect, (8, 4), &big)], rect, &mut canvas, 4, 2);
        assert!(canvas.chunks_exact(4).all(|p| p == [1, 2, 3, 4]));
    }

    #[test]
    fn picture_fits_the_encoder_and_is_even() {
        assert_eq!(picture_size(3440, 1440), (3440, 1440), "one ultrawide is not scaled");
        let (w, h) = picture_size(6000, 1440); // ultrawide + 1440p side by side
        assert!(w <= MAX_WIDTH && h <= MAX_HEIGHT);
        assert_eq!((w % 2, h % 2), (0, 0));
        assert_eq!(w, 3840);
        assert!((h as f64 - 1440.0 * 3840.0 / 6000.0).abs() <= 2.0, "keeps the shape: {h}");
        assert_eq!(picture_size(3441, 1441), (3440, 1440), "odd sizes round down to even");
    }

    #[test]
    fn scaling_keeps_solid_colours_and_halves_cleanly() {
        let src = solid(8, 4, [10, 20, 30, 255]);
        let mut dst = Vec::new();
        scale_bgra(&src, 8, 4, &mut dst, 4, 2);
        assert_eq!(dst.len(), 4 * 2 * 4);
        assert!(dst.chunks_exact(4).all(|p| p == [10, 20, 30, 255]));

        // Left half black, right half white: the edges stay put after scaling.
        let mut split = vec![0u8; 8 * 2 * 4];
        for y in 0..2 {
            for x in 4..8 {
                split[(y * 8 + x) * 4..(y * 8 + x) * 4 + 4].copy_from_slice(&[255; 4]);
            }
        }
        scale_bgra(&split, 8, 2, &mut dst, 4, 2);
        assert_eq!(pixel(&dst, 4, 0, 0), [0; 4]);
        assert_eq!(pixel(&dst, 4, 3, 1), [255; 4]);
    }
}
