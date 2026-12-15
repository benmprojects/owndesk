//! From the host's H.264 to a picture the size of the terminal: decoding
//! (OpenH264, on the processor), and fitting the picture into the space the
//! terminal has, keeping its shape.

use openh264::decoder::{DecodedYUV, Decoder};
use openh264::formats::YUVSource;

use super::draw::Rgb;

/// Where the picture goes, in the terminal's pixels: the size it is drawn
/// at, and its offset inside the space it was fitted into.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fit {
    pub width: usize,
    pub height: usize,
    pub left: usize,
    pub top: usize,
}

/// The largest size with the source's shape that fits in `space`, centred.
/// `pixel_aspect` is a drawn pixel's width over its height (1.0 for square).
pub fn fit(source: (usize, usize), space: (usize, usize), pixel_aspect: f64) -> Fit {
    let (sw, sh) = (source.0.max(1) as f64, source.1.max(1) as f64);
    let (aw, ah) = (space.0.max(1) as f64, space.1.max(1) as f64);
    // In drawn pixels the source is this wide for each pixel of height.
    let shape = sw / sh / pixel_aspect;
    let (mut w, mut h) = (aw, aw / shape);
    if h > ah {
        h = ah;
        w = ah * shape;
    }
    let (w, h) = (w.floor().max(1.0) as usize, h.floor().max(1.0) as usize);
    Fit { width: w, height: h, left: (space.0.saturating_sub(w)) / 2, top: (space.1.saturating_sub(h)) / 2 }
}

/// BT.601 limited range, as OpenH264 gives it, to RGB.
fn rgb(y: u8, u: u8, v: u8) -> [u8; 3] {
    let c = f32::from(y) - 16.0;
    let d = f32::from(u) - 128.0;
    let e = f32::from(v) - 128.0;
    let clamp = |x: f32| x.round().clamp(0.0, 255.0) as u8;
    [clamp(1.164 * c + 1.596 * e), clamp(1.164 * c - 0.392 * d - 0.813 * e), clamp(1.164 * c + 2.017 * d)]
}

/// A decoded picture, copied out of the decoder (which reuses its buffers).
pub struct Planes {
    pub width: usize,
    pub height: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    y_stride: usize,
    uv_stride: usize,
}

impl Planes {
    fn copy(yuv: &DecodedYUV<'_>) -> Self {
        let (width, height) = yuv.dimensions();
        let (y_stride, uv_stride, _) = yuv.strides();
        Planes { width, height, y: yuv.y().to_vec(), u: yuv.u().to_vec(), v: yuv.v().to_vec(), y_stride, uv_stride }
    }

    /// Scales straight to `width`×`height` RGB. Shrinking averages up to 2×2
    /// source pixels for each one (thin lines and text survive better than
    /// with one), and no full-size RGB copy is made first.
    pub fn scale(&self, width: usize, height: usize) -> Rgb {
        let (sw, sh) = (self.width, self.height);
        let mut out = Rgb::new(width, height);
        let step_x = sw as f64 / width.max(1) as f64;
        let step_y = sh as f64 / height.max(1) as f64;
        let sub_x = if step_x >= 2.0 { 2 } else { 1 };
        let sub_y = if step_y >= 2.0 { 2 } else { 1 };
        for oy in 0..height {
            for ox in 0..width {
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                for j in 0..sub_y {
                    let sy = (((oy as f64 + (j as f64 + 0.5) / sub_y as f64) * step_y) as usize).min(sh - 1);
                    for i in 0..sub_x {
                        let sx = (((ox as f64 + (i as f64 + 0.5) / sub_x as f64) * step_x) as usize).min(sw - 1);
                        let ci = (sy / 2) * self.uv_stride + sx / 2;
                        let [pr, pg, pb] = rgb(self.y[sy * self.y_stride + sx], self.u[ci], self.v[ci]);
                        r += u32::from(pr);
                        g += u32::from(pg);
                        b += u32::from(pb);
                    }
                }
                let n = (sub_x * sub_y) as u32;
                let at = (oy * width + ox) * 3;
                out.data[at] = (r / n) as u8;
                out.data[at + 1] = (g / n) as u8;
                out.data[at + 2] = (b / n) as u8;
            }
        }
        out
    }
}

/// Turns whole H.264 pictures into decoded ones, keeping its place between
/// them (each picture after a key picture depends on the ones before).
pub struct Video {
    decoder: Decoder,
}

impl Video {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Video { decoder: Decoder::new()? })
    }

    /// Decodes one picture. Err when the decoder lost its place: ask the host
    /// for a key picture.
    pub fn decode(&mut self, h264: &[u8]) -> anyhow::Result<Option<Planes>> {
        Ok(self.decoder.decode(h264)?.map(|picture| Planes::copy(&picture)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_picture_fits_by_width_and_is_centred_top_to_bottom() {
        let f = fit((1920, 1080), (1000, 1000), 1.0);
        assert_eq!((f.width, f.height), (1000, 562));
        assert_eq!((f.left, f.top), (0, 219));
    }

    #[test]
    fn a_tall_picture_fits_by_height() {
        let f = fit((1080, 2400), (1000, 600), 1.0);
        assert_eq!(f.height, 600);
        assert_eq!(f.width, 270);
        assert_eq!(f.left, 365);
    }

    #[test]
    fn half_block_cells_keep_the_shape() {
        // Half blocks are square-ish already; non-square pixels stretch the other way.
        let square = fit((1600, 900), (160, 90), 1.0);
        assert_eq!((square.width, square.height), (160, 90));
        let tall_pixels = fit((1600, 900), (160, 90), 0.5);
        assert_eq!(tall_pixels.height, 45, "pixels twice as tall need half as many rows");
    }

    #[test]
    fn scaling_down_averages_and_keeps_colours() {
        // 4×2 black and white stripes (limited-range Y), grey chroma.
        let planes = Planes { width: 4, height: 2, y: vec![16, 235, 16, 235, 16, 235, 16, 235], u: vec![128, 128], v: vec![128, 128], y_stride: 4, uv_stride: 2 };
        let half = planes.scale(2, 1);
        assert_eq!(half.width, 2);
        let [r, g, b] = half.pixel(0, 0);
        assert!((120..=135).contains(&r) && r == g && g == b, "stripes average to grey, got {r},{g},{b}");
        let same = planes.scale(4, 2);
        assert_eq!(same.pixel(1, 0), [255, 255, 255]);
    }

    #[test]
    fn video_colours_come_out_right() {
        assert_eq!(rgb(16, 128, 128), [0, 0, 0]);
        assert_eq!(rgb(235, 128, 128), [255, 255, 255]);
        let [r, g, b] = rgb(81, 90, 240);
        assert!(r > 240 && g < 10 && b < 10, "pure red, got {r},{g},{b}");
    }
}
