//! Drawing a picture in a terminal, three ways:
//!
//! * **Kitty graphics** (kitty, WezTerm, Ghostty, Konsole): the pixels
//!   themselves, zlib-compressed and base64'd, replacing the last picture.
//! * **Sixel** (Windows Terminal 1.22+, foot, mlterm, xterm -ti vt340): the
//!   pixels in 256 colours, six rows at a time.
//! * **Half blocks** (any terminal with 24-bit colour): each character cell is
//!   two pixels, the upper half block `▀` coloured as the top one over a
//!   background coloured as the bottom one. Only the cells that changed since
//!   the last picture are written again.
//!
//! Everything here builds bytes for the terminal; nothing is written directly,
//! so it can be tested.

use std::fmt::Write as _;

use base64::Engine as _;

/// A picture as RGB, three bytes a pixel, row after row.
#[derive(Clone, Debug, PartialEq)]
pub struct Rgb {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl Rgb {
    pub fn new(width: usize, height: usize) -> Self {
        Rgb { width, height, data: vec![0; width * height * 3] }
    }

    pub fn pixel(&self, x: usize, y: usize) -> [u8; 3] {
        let i = (y * self.width + x) * 3;
        [self.data[i], self.data[i + 1], self.data[i + 2]]
    }
}

/// Moves the cursor to a cell (0-based).
pub fn goto(out: &mut String, column: u16, row: u16) {
    let _ = write!(out, "\x1b[{};{}H", row + 1, column + 1);
}

// ── Kitty ──────────────────────────────────────────────────────────────────

/// One picture in the Kitty graphics protocol, at the cursor. Image 1,
/// placement 1, so each picture replaces the last; `q=2` keeps the terminal
/// quiet, and `C=1` leaves the cursor where it was.
pub fn kitty(picture: &Rgb, column: u16, row: u16) -> String {
    let packed = miniz_oxide::deflate::compress_to_vec_zlib(&picture.data, 1);
    let encoded = base64::engine::general_purpose::STANDARD.encode(packed);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 4096 * 16 + 64);
    goto(&mut out, column, row);
    let chunks: Vec<&[u8]> = encoded.as_bytes().chunks(4096).collect();
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            let _ = write!(out, "\x1b_Ga=T,f=24,o=z,s={},v={},i=1,p=1,q=2,C=1,m={more};", picture.width, picture.height);
        } else {
            let _ = write!(out, "\x1b_Gm={more};");
        }
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push_str("\x1b\\");
    }
    out
}

/// Removes the Kitty picture (on the way out).
pub const KITTY_CLEAR: &str = "\x1b_Ga=d,d=A,q=2\x1b\\";

// ── Sixel ──────────────────────────────────────────────────────────────────

/// The palette: a 6×6×6 colour cube (216 colours) plus 24 greys.
const LEVELS: [u8; 6] = [0, 51, 102, 153, 204, 255];

fn level(v: u8) -> usize {
    ((usize::from(v) * 5 + 127) / 255).min(5)
}

/// The palette entry nearest a colour.
pub fn palette_index([r, g, b]: [u8; 3]) -> u8 {
    let (ri, gi, bi) = (level(r), level(g), level(b));
    let cube = (ri * 36 + gi * 6 + bi) as u8;
    // Greys get one of 24 finer steps when the channels are close.
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    if max - min < 12 {
        let grey = (u16::from(r) + u16::from(g) + u16::from(b)) / 3;
        let step = ((grey * 23 + 127) / 255) as u8;
        return 216 + step;
    }
    cube
}

fn palette_rgb(index: u8) -> [u8; 3] {
    if index >= 216 {
        let v = (u16::from(index - 216) * 255 / 23) as u8;
        return [v, v, v];
    }
    let i = usize::from(index);
    [LEVELS[i / 36], LEVELS[i / 6 % 6], LEVELS[i % 6]]
}

/// One picture as Sixel, at the cursor.
pub fn sixel(picture: &Rgb, column: u16, row: u16) -> String {
    let (w, h) = (picture.width, picture.height);
    let indices: Vec<u8> = picture.data.chunks_exact(3).map(|p| palette_index([p[0], p[1], p[2]])).collect();
    let mut out = String::with_capacity(w * h / 2);
    goto(&mut out, column, row);
    // P2 = 1: pixels not drawn stay as they are (there are none here).
    let _ = write!(out, "\x1bP0;1;0q\"1;1;{w};{h}");
    let mut used = [false; 240];
    for &i in &indices {
        used[usize::from(i)] = true;
    }
    for (i, _) in used.iter().enumerate().filter(|(_, u)| **u) {
        let [r, g, b] = palette_rgb(i as u8);
        let pct = |v: u8| u32::from(v) * 100 / 255;
        let _ = write!(out, "#{i};2;{};{};{}", pct(r), pct(g), pct(b));
    }
    let mut bits = vec![0u8; w];
    for band in (0..h).step_by(6) {
        let rows = (h - band).min(6);
        let mut present = [false; 240];
        for y in band..band + rows {
            for &i in &indices[y * w..y * w + w] {
                present[usize::from(i)] = true;
            }
        }
        let mut first = true;
        for colour in (0..240).filter(|&c| present[c]) {
            bits.iter_mut().for_each(|b| *b = 0);
            for y in 0..rows {
                let line = &indices[(band + y) * w..(band + y) * w + w];
                for (x, &i) in line.iter().enumerate() {
                    if usize::from(i) == colour {
                        bits[x] |= 1 << y;
                    }
                }
            }
            if !first {
                out.push('$');
            }
            first = false;
            let _ = write!(out, "#{colour}");
            // Run-length encode, leaving off empty columns at the end.
            let end = bits.iter().rposition(|&b| b != 0).map_or(0, |p| p + 1);
            let mut x = 0;
            while x < end {
                let b = bits[x];
                let mut run = 1;
                while x + run < end && bits[x + run] == b {
                    run += 1;
                }
                let c = char::from(63 + b);
                if run > 3 {
                    let _ = write!(out, "!{run}{c}");
                } else {
                    (0..run).for_each(|_| out.push(c));
                }
                x += run;
            }
        }
        out.push('-');
    }
    out.push_str("\x1b\\");
    out
}

// ── half blocks ────────────────────────────────────────────────────────────

/// What each cell showed last time (top and bottom colour), so only changes
/// are sent.
#[derive(Default)]
pub struct Blocks {
    last: Vec<Option<([u8; 3], [u8; 3])>>,
    columns: usize,
    origin: (u16, u16),
}

impl Blocks {
    /// Forget what is on the screen (after a resize or a redraw).
    pub fn reset(&mut self) {
        self.last.clear();
    }

    /// The picture (one pixel per cell across, two per cell down) at a cell.
    pub fn draw(&mut self, picture: &Rgb, column: u16, row: u16) -> String {
        let columns = picture.width;
        let rows = picture.height / 2;
        if self.columns != columns || self.origin != (column, row) || self.last.len() != columns * rows {
            // Nothing is known to be on the screen: every cell is drawn.
            self.last = vec![None; columns * rows];
            self.columns = columns;
            self.origin = (column, row);
        }
        let mut out = String::new();
        let (mut fg, mut bg): (Option<[u8; 3]>, Option<[u8; 3]>) = (None, None);
        for y in 0..rows {
            let mut cursor_here: Option<usize> = None;
            for x in 0..columns {
                let top = picture.pixel(x, y * 2);
                let bottom = picture.pixel(x, y * 2 + 1);
                let cell = &mut self.last[y * columns + x];
                if *cell == Some((top, bottom)) {
                    continue;
                }
                *cell = Some((top, bottom));
                if cursor_here != Some(x) {
                    goto(&mut out, column + x as u16, row + y as u16);
                }
                if fg != Some(top) {
                    let _ = write!(out, "\x1b[38;2;{};{};{}m", top[0], top[1], top[2]);
                    fg = Some(top);
                }
                if bg != Some(bottom) {
                    let _ = write!(out, "\x1b[48;2;{};{};{}m", bottom[0], bottom[1], bottom[2]);
                    bg = Some(bottom);
                }
                out.push('\u{2580}');
                cursor_here = Some(x + 1);
            }
        }
        if !out.is_empty() {
            out.push_str("\x1b[0m");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: usize, h: usize, colour: [u8; 3]) -> Rgb {
        Rgb { width: w, height: h, data: colour.iter().copied().cycle().take(w * h * 3).collect() }
    }

    #[test]
    fn the_palette_keeps_primaries_and_greys() {
        assert_eq!(palette_rgb(palette_index([255, 0, 0])), [255, 0, 0]);
        assert_eq!(palette_rgb(palette_index([0, 0, 255])), [0, 0, 255]);
        assert_eq!(palette_rgb(palette_index([0, 0, 0])), [0, 0, 0]);
        assert_eq!(palette_rgb(palette_index([255, 255, 255])), [255, 255, 255]);
        let [g, _, _] = palette_rgb(palette_index([128, 128, 128]));
        assert!((120..=136).contains(&g), "a mid grey stays mid grey, got {g}");
    }

    #[test]
    fn sixel_is_framed_and_run_length_encoded() {
        let out = sixel(&solid(20, 12, [255, 0, 0]), 0, 1);
        assert!(out.starts_with("\x1b[2;1H\x1bP0;1;0q\"1;1;20;12"));
        assert!(out.ends_with("-\x1b\\"));
        // Two bands of six rows, each one run of 20 full columns.
        assert_eq!(out.matches("!20~").count(), 2, "{out:?}");
    }

    #[test]
    fn kitty_replaces_one_image_in_chunks() {
        let out = kitty(&solid(64, 64, [10, 20, 30]), 0, 0);
        assert!(out.contains("a=T,f=24,o=z,s=64,v=64,i=1,p=1,q=2,C=1,m=0;"), "a small picture is one chunk");
        let mut seed = 1u32;
        let noise = (0..256 * 256 * 3).map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        });
        let noisy = Rgb { width: 256, height: 256, data: noise.collect() };
        let big = kitty(&noisy, 0, 0);
        assert!(big.contains(",m=1;") && big.contains("\x1b_Gm=0;"), "a big one is several, the last saying so");
    }

    #[test]
    fn blocks_send_only_what_changed() {
        let mut blocks = Blocks::default();
        let first = blocks.draw(&solid(4, 4, [0, 0, 0]), 0, 0);
        assert_eq!(first.matches('\u{2580}').count(), 8, "every cell the first time");
        assert!(blocks.draw(&solid(4, 4, [0, 0, 0]), 0, 0).is_empty(), "nothing when nothing changed");
        let mut changed = solid(4, 4, [0, 0, 0]);
        changed.data[0..3].copy_from_slice(&[255, 255, 255]);
        let out = blocks.draw(&changed, 0, 0);
        assert_eq!(out.matches('\u{2580}').count(), 1);
        assert!(out.contains("\x1b[38;2;255;255;255m"));
    }
}
