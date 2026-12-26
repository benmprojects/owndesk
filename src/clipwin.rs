//! The Windows clipboard: text, pictures and copied files. Shared by the host
//! and the Windows client (the client includes this file by path).
//!
//! Pictures travel as PNG; on the clipboard they are a 32-bit CF_DIB. Copied
//! files are CF_HDROP. Nothing here keeps clipboard contents.
//!
//! Password managers mark what they copy, so that clipboard history and
//! syncing leave it alone. OwnDesk does too: `read` says only that something
//! private is there, `read_private` is for when the person asked for it, and
//! `write_private` passes the marks on and doesn't leave the text there long.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::core::{PCWSTR, w};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;

/// Text longer than this is not synced (characters).
pub const MAX_TEXT: usize = 1 << 20;
/// Pictures bigger than this many pixels are not synced (about 8K by 4K).
const MAX_PIXELS: u64 = 40_000_000;

/// How long private text that OwnDesk put on the clipboard stays there.
const PRIVATE_FOR: Duration = Duration::from_secs(60);

/// What is on the clipboard.
pub enum Content {
    Empty,
    /// Marked private by the program that copied it (a password manager, say).
    /// `text`: whether it is text, the only kind `read_private` gives.
    Private { text: bool },
    Text(String),
    /// A picture, as PNG.
    Image(Vec<u8>),
    #[allow(dead_code)] // the Windows client only writes files
    Files(Vec<PathBuf>),
}

/// Changes whenever anything is put on the clipboard.
pub fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Waits until the clipboard has stopped changing for a moment (a program
/// copying puts several formats on it, one after another), and returns its
/// sequence number then.
pub fn settled() -> u32 {
    let mut seen = sequence();
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(150));
        let now = sequence();
        if now == seen {
            break;
        }
        seen = now;
    }
    seen
}

/// Holds the clipboard open; closes it when dropped.
struct Open;

impl Open {
    fn new() -> Result<Open> {
        // Another program may have it open for a moment.
        for _ in 0..25 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Open);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        bail!("the clipboard is busy")
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn available(format: u32) -> bool {
    unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

/// The bytes of a clipboard format, copied out.
fn data(format: u32) -> Option<Vec<u8>> {
    unsafe {
        let handle = GetClipboardData(format).ok()?;
        let global = HGLOBAL(handle.0);
        let size = GlobalSize(global);
        let at = GlobalLock(global) as *const u8;
        if at.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(at, size).to_vec();
        let _ = GlobalUnlock(global);
        Some(bytes)
    }
}

/// Whether `DWORD` clipboard data says no. Anything else isn't a no.
fn says_no(bytes: Option<Vec<u8>>) -> bool {
    bytes.is_some_and(|b| b.len() >= 4 && u32_at(&b, 0) == 0)
}

fn named(name: PCWSTR) -> u32 {
    unsafe { RegisterClipboardFormatW(name) }
}

/// The marks: "leave this out of anything that watches the clipboard" (being
/// there is enough), and "may this go in the history" and "may this be sent
/// to other devices" (a zero is a no). KeePass and others also use the older
/// "Clipboard Viewer Ignore".
const KEEP_OUT: PCWSTR = w!("ExcludeClipboardContentFromMonitorProcessing");
const IGNORE: PCWSTR = w!("Clipboard Viewer Ignore");
const HISTORY: PCWSTR = w!("CanIncludeInClipboardHistory");
const CLOUD: PCWSTR = w!("CanUploadToCloudClipboard");

/// Whether what is on the (open) clipboard is marked private.
fn is_private() -> bool {
    [KEEP_OUT, IGNORE].into_iter().any(|name| available(named(name))) || [HISTORY, CLOUD].into_iter().any(|name| {
        let format = named(name);
        available(format) && says_no(data(format))
    })
}

/// The (open) clipboard's text.
fn text() -> Option<String> {
    let bytes = available(CF_UNICODETEXT).then(|| data(CF_UNICODETEXT))??;
    let wide: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    Some(String::from_utf16_lossy(&wide[..end]))
}

/// The private text copied at `seq`, for when the person asked for it. None
/// if something else has been copied since, or it isn't private text.
pub fn read_private(seq: u32) -> Result<Option<String>> {
    let _open = Open::new()?;
    // Nothing can change it while it is held open.
    if sequence() != seq || !is_private() {
        return Ok(None);
    }
    Ok(text().filter(|t| !t.is_empty()))
}

/// Reads the clipboard: copied files first, then text, then a picture.
/// Call it a moment after a change (see `settled`), so the program copying
/// has finished; the clipboard is held only while its bytes are copied out.
pub fn read() -> Result<Content> {
    let open = Open::new()?;
    if available(CF_HDROP) {
        let handle = unsafe { GetClipboardData(CF_HDROP) }.context("reading the copied files")?;
        let drop = HDROP(handle.0);
        let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
        let mut files = Vec::new();
        for i in 0..count {
            let len = unsafe { DragQueryFileW(drop, i, None) } as usize;
            let mut buffer = vec![0u16; len + 1];
            let got = unsafe { DragQueryFileW(drop, i, Some(&mut buffer)) } as usize;
            files.push(PathBuf::from(String::from_utf16_lossy(&buffer[..got])));
        }
        return Ok(Content::Files(files));
    }
    if is_private() {
        return Ok(Content::Private { text: available(CF_UNICODETEXT) });
    }
    if let Some(text) = text() {
        return Ok(Content::Text(text));
    }
    if available(CF_DIB) {
        if let Some(dib) = data(CF_DIB) {
            drop(open); // convert after letting go of the clipboard
            return Ok(match dib_to_png(&dib) {
                Ok(png) => Content::Image(png),
                Err(_) => Content::Empty, // a kind of picture we don't convert
            });
        }
    }
    Ok(Content::Empty)
}

/// Puts `bytes` on the (open, emptied) clipboard as `format`.
fn put(format: u32, bytes: &[u8]) -> Result<()> {
    unsafe {
        let global = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let at = GlobalLock(global) as *mut u8;
        if at.is_null() {
            let _ = GlobalFree(Some(global));
            bail!("out of memory");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), at, bytes.len());
        let _ = GlobalUnlock(global);
        if let Err(e) = SetClipboardData(format, Some(HANDLE(global.0))) {
            let _ = GlobalFree(Some(global));
            return Err(e.into());
        }
        Ok(()) // the clipboard owns it now
    }
}

/// Text as CF_UNICODETEXT. Lone line feeds become CR LF, as Windows programs
/// expect.
fn wide(text: &str) -> Vec<u8> {
    let mut wide: Vec<u16> = Vec::with_capacity(text.len() + 8);
    let mut previous = 0u16;
    for unit in text.encode_utf16() {
        if unit == b'\n' as u16 && previous != b'\r' as u16 {
            wide.push(b'\r' as u16);
        }
        wide.push(unit);
        previous = unit;
    }
    wide.push(0);
    wide.iter().flat_map(|u| u.to_le_bytes()).collect()
}

/// Replaces the clipboard with text.
pub fn write_text(text: &str) -> Result<()> {
    let bytes = wide(text);
    let _open = Open::new()?;
    unsafe { EmptyClipboard() }?;
    put(CF_UNICODETEXT, &bytes)
}

/// Replaces the clipboard with text marked private, so this computer's own
/// clipboard history and syncing leave it out, and takes it off again after
/// a minute unless something else has been copied by then.
pub fn write_private(text: &str) -> Result<()> {
    let bytes = wide(text);
    {
        let _open = Open::new()?;
        unsafe { EmptyClipboard() }?;
        // The marks first: without them the text isn't put there at all.
        put(named(KEEP_OUT), &1u32.to_le_bytes())?;
        put(named(HISTORY), &0u32.to_le_bytes())?;
        put(named(CLOUD), &0u32.to_le_bytes())?;
        put(CF_UNICODETEXT, &bytes)?;
    }
    let mine = sequence();
    std::thread::spawn(move || {
        std::thread::sleep(PRIVATE_FOR);
        let _ = clear_if(mine);
    });
    Ok(())
}

/// Empties the clipboard if nothing has been copied since `seq`.
fn clear_if(seq: u32) -> Result<bool> {
    let _open = Open::new()?;
    if sequence() != seq {
        return Ok(false);
    }
    unsafe { EmptyClipboard() }?;
    Ok(true)
}

/// Replaces the clipboard with a picture given as PNG.
pub fn write_image(png: &[u8]) -> Result<()> {
    let dib = png_to_dib(png)?;
    let _open = Open::new()?;
    unsafe { EmptyClipboard() }?;
    put(CF_DIB, &dib)
}

/// Replaces the clipboard with files, as if they were copied in Explorer.
pub fn write_files(paths: &[PathBuf]) -> Result<()> {
    // DROPFILES: offset of the list, a point, "non-client" and "wide" flags.
    let mut bytes: Vec<u8> = Vec::new();
    bytes.extend_from_slice(&20u32.to_le_bytes());
    bytes.extend_from_slice(&[0u8; 8]);
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    for path in paths {
        for unit in path.as_os_str().to_string_lossy().encode_utf16().chain([0]) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
    }
    bytes.extend_from_slice(&[0, 0]);
    let _open = Open::new()?;
    unsafe { EmptyClipboard() }?;
    put(CF_HDROP, &bytes)?;
    // Tell Explorer these were copied, not cut.
    let effect = unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) };
    if effect != 0 {
        let _ = put(effect, &1u32.to_le_bytes());
    }
    Ok(())
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// A 24- or 32-bit device-independent bitmap, as PNG.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>> {
    if dib.len() < 40 {
        bail!("not a picture");
    }
    let header = u32_at(dib, 0) as usize;
    let width = u32_at(dib, 4) as i32;
    let height = u32_at(dib, 8) as i32;
    let bits = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32_at(dib, 16);
    let colours = u32_at(dib, 32) as usize;
    if width <= 0 || height == 0 || header < 40 || !(bits == 24 || bits == 32) || !(compression == 0 || compression == 3) {
        bail!("an unsupported kind of picture");
    }
    let (w, h) = (width as usize, height.unsigned_abs() as usize);
    if (w as u64) * (h as u64) > MAX_PIXELS {
        bail!("the picture is too big");
    }
    // Colour masks follow a plain 40-byte header when the compression is BI_BITFIELDS.
    let masks = if compression == 3 && header == 40 { 12 } else { 0 };
    let start = header + masks + colours * 4;
    let stride = (w * bits as usize).div_ceil(32) * 4;
    if dib.len() < start + stride * h {
        bail!("the picture is cut short");
    }
    let mut rgba = vec![0u8; w * h * 4];
    let mut any_alpha = false;
    for row in 0..h {
        let source = if height > 0 { h - 1 - row } else { row }; // bottom-up unless the height is negative
        let line = &dib[start + source * stride..];
        for x in 0..w {
            let (b, g, r, a) = if bits == 32 {
                let p = &line[x * 4..x * 4 + 4];
                (p[0], p[1], p[2], p[3])
            } else {
                let p = &line[x * 3..x * 3 + 3];
                (p[0], p[1], p[2], 255)
            };
            any_alpha |= a != 0;
            let out = &mut rgba[(row * w + x) * 4..][..4];
            out.copy_from_slice(&[r, g, b, a]);
        }
    }
    if !any_alpha {
        // Most programs leave the fourth byte zero: that means opaque, not invisible.
        rgba.chunks_exact_mut(4).for_each(|p| p[3] = 255);
    }
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, w as u32, h as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.write_header()?.write_image_data(&rgba)?;
    }
    Ok(png)
}

/// PNG to a bottom-up 32-bit device-independent bitmap.
pub fn png_to_dib(png: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(png), png::Limits { bytes: (MAX_PIXELS * 4) as usize });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().context("not a PNG picture")?;
    let mut pixels = vec![0u8; reader.output_buffer_size().ok_or_else(|| anyhow!("the picture is too big"))?];
    let info = reader.next_frame(&mut pixels)?;
    let (w, h) = (info.width as usize, info.height as usize);
    if (w as u64) * (h as u64) > MAX_PIXELS {
        bail!("the picture is too big");
    }
    let channels = match info.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => bail!("an unsupported kind of PNG"),
    };
    let mut dib = Vec::with_capacity(40 + w * h * 4);
    for value in [40u32, w as u32, h as u32] {
        dib.extend_from_slice(&value.to_le_bytes());
    }
    dib.extend_from_slice(&1u16.to_le_bytes()); // planes
    dib.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&((w * h * 4) as u32).to_le_bytes());
    dib.extend_from_slice(&[0u8; 16]); // resolution and palette
    for row in (0..h).rev() {
        let line = &pixels[row * info.line_size..];
        for x in 0..w {
            let p = &line[x * channels..x * channels + channels];
            let (r, g, b, a) = match channels {
                1 => (p[0], p[0], p[0], 255),
                2 => (p[0], p[0], p[0], p[1]),
                3 => (p[0], p[1], p[2], 255),
                _ => (p[0], p[1], p[2], p[3]),
            };
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    Ok(dib)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_survive_the_round_trip() {
        // 2×2: red, green / blue, half-transparent white.
        let mut png = Vec::new();
        {
            let mut e = png::Encoder::new(&mut png, 2, 2);
            e.set_color(png::ColorType::Rgba);
            e.set_depth(png::BitDepth::Eight);
            e.write_header().unwrap().write_image_data(&[255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 128]).unwrap();
        }
        let dib = png_to_dib(&png).unwrap();
        assert_eq!(dib.len(), 40 + 16);
        // Bottom-up: the first row stored is the bottom one (blue, white).
        assert_eq!(&dib[40..44], &[255, 0, 0, 255]);
        let back = dib_to_png(&dib).unwrap();
        assert_eq!(png_to_dib(&back).unwrap(), dib);
    }

    #[test]
    fn only_a_zero_is_a_no() {
        assert!(says_no(Some(vec![0, 0, 0, 0])));
        assert!(!says_no(Some(vec![1, 0, 0, 0])));
        assert!(!says_no(Some(vec![0])), "too short to say anything");
        assert!(!says_no(None));
    }

    /// Gives this process a window station of its own, and with it a clipboard
    /// of its own: the one the person is using isn't touched.
    fn own_clipboard() {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn CreateWindowStationW(name: *const u16, flags: u32, access: u32, security: *const u8) -> isize;
            fn SetProcessWindowStation(station: isize) -> i32;
        }
        unsafe {
            let station = CreateWindowStationW(std::ptr::null(), 0, 0x37F, std::ptr::null());
            assert!(station != 0 && SetProcessWindowStation(station) != 0, "no clipboard of its own: {}", std::io::Error::last_os_error());
        }
    }

    #[test]
    #[ignore = "moves the whole test process to a clipboard of its own; run it alone"]
    fn private_text_keeps_its_marks() {
        own_clipboard();
        assert!(matches!(read().unwrap(), Content::Empty), "a clipboard nobody has used");

        write_private("hunter2\nline two").unwrap();
        let seq = sequence();
        assert!(matches!(read().unwrap(), Content::Private { text: true }));
        assert_eq!(read_private(seq).unwrap().as_deref(), Some("hunter2\r\nline two"));
        assert_eq!(read_private(seq.wrapping_sub(1)).unwrap(), None, "an earlier copy");

        write_text("ordinary").unwrap();
        assert!(matches!(read().unwrap(), Content::Text(t) if t == "ordinary"));
        assert_eq!(read_private(sequence()).unwrap(), None, "not private");
        assert!(!clear_if(seq).unwrap(), "something newer is left alone");
        assert!(clear_if(sequence()).unwrap());
        assert!(matches!(read().unwrap(), Content::Empty));
    }

    #[test]
    fn opaque_when_no_alpha_given() {
        let mut dib = Vec::new();
        for v in [40u32, 1, 1] {
            dib.extend_from_slice(&v.to_le_bytes());
        }
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&[0u8; 24]);
        dib.extend_from_slice(&[10, 20, 30, 0]);
        let png = dib_to_png(&dib).unwrap();
        let back = png_to_dib(&png).unwrap();
        assert_eq!(&back[40..44], &[10, 20, 30, 255]);
    }
}
