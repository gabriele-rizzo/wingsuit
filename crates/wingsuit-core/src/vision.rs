//! Screenshots for a vision model, independent of how the screen is grabbed:
//! the [`Frame`] sent to the model and how its pixels map back to the screen,
//! and the pipeline from raw BGRA screen pixels to a downscaled, marked and
//! gridded PNG (and close-ups). The platform backends only grab pixels.

use std::sync::Arc;

use crate::Rect;

/// Longest side of the image sent to the model. Smaller is cheaper (tokens
/// grow with pixels) but less precise for clicking.
/// 1024: as accurate as 1280 in the precision eval (grid cells, 12 px words,
/// 18 px icons, a slider), about 15% cheaper per smart step.
pub const MAX_SIDE: u32 = 1024;

/// Longest side of a screenshot sent to the model: `MAX_SIDE`, or
/// `WINGSUIT_VISION_MAX_SIDE` (256-4096) to trade accuracy for tokens
/// (image tokens grow with the area).
pub fn max_side() -> u32 {
    static SIDE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *SIDE.get_or_init(|| std::env::var("WINGSUIT_VISION_MAX_SIDE").ok().and_then(|v| v.trim().parse().ok()).map(|v: u32| v.clamp(256, 4096)).unwrap_or(MAX_SIDE))
}

/// Grid spacing in screenshot pixels, when [`grid`] is on.
pub const GRID_STEP: u32 = 100;

/// Grid spacing on a close-up, in screenshot pixels.
pub const ZOOM_GRID_STEP: u32 = 10;

/// Paint a labelled coordinate grid on screenshots (off: `WINGSUIT_VISION_GRID=0`).
/// Vision evals, first clicks that missed: blue square 4/4 without it, 1/2
/// with it; 12/12 tasks passed with it.
pub fn grid() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WINGSUIT_VISION_GRID").is_none_or(|v| v != "0"))
}

/// A screenshot plus how its pixels map to the screen. Cheap to clone (the
/// engine keeps the last one and hands it around every step).
#[derive(Debug, Clone)]
pub struct Frame {
    pub png: Arc<[u8]>,
    /// The pixels encoded in `png` (RGB, row-major, marks and grid included),
    /// so two frames compare without decoding. `None` when the backend only
    /// has the PNG.
    pub rgb: Option<Arc<[u8]>>,
    pub width: u32,
    pub height: u32,
    /// Screen rectangle the image covers (physical pixels).
    pub screen: Rect,
}

impl Frame {
    /// Screenshot pixel -> screen point.
    pub fn to_screen(&self, x: f32, y: f32) -> (i32, i32) {
        let sx = self.screen.left as f32 + x.clamp(0.0, self.width as f32 - 1.0) * (self.screen.right - self.screen.left) as f32 / self.width as f32;
        let sy = self.screen.top as f32 + y.clamp(0.0, self.height as f32 - 1.0) * (self.screen.bottom - self.screen.top) as f32 / self.height as f32;
        (sx.round() as i32, sy.round() as i32)
    }
}

/// The screenshot for the model from `raw`, the screen's pixels in `rect`
/// (BGRA, row-major): downscaled to fit [`max_side`], with these elements
/// (screen rectangles) outlined and tagged with their ids, and the grid when on.
pub fn frame_from_bgra(raw: &[u8], rect: Rect, marks: &[(Rect, usize)]) -> Result<Frame, png::EncodingError> {
    let (w, h) = ((rect.right - rect.left).max(0) as usize, (rect.bottom - rect.top).max(0) as usize);
    let (mut rgb, ow, oh) = downscale(raw, w, h, max_side());
    if !marks.is_empty() {
        let (sx, sy) = (ow as f32 / w as f32, oh as f32 / h as f32);
        let px: Vec<([i32; 4], usize)> = marks
            .iter()
            .map(|(r, id)| {
                let f = |x: i32, left: i32, s: f32| ((x - left) as f32 * s).round() as i32;
                ([f(r.left, rect.left, sx), f(r.top, rect.top, sy), f(r.right, rect.left, sx), f(r.bottom, rect.top, sy)], *id)
            })
            .collect();
        crate::grid::marks(&mut rgb, ow, oh, &px);
    }
    if grid() {
        crate::grid::draw(&mut rgb, ow, oh, GRID_STEP);
    }
    let png = encode(&rgb, ow, oh)?;
    Ok(Frame { png: png.into(), rgb: Some(rgb.into()), width: ow, height: oh, screen: rect })
}

/// Box-filter `raw` (BGRA, `w` x `h`) down to fit `side`, as RGB. Sums whole
/// source rows into per-column totals first, so the screen is read once, in
/// order (same result as averaging each box directly).
pub fn downscale(raw: &[u8], w: usize, h: usize, side: u32) -> (Vec<u8>, u32, u32) {
    if w == 0 || h == 0 || raw.len() < w * h * 4 {
        return (vec![0; 3], 1, 1);
    }
    let scale = (w.max(h) as f32 / side as f32).max(1.0);
    let (ow, oh) = (((w as f32) / scale).round().max(1.0) as u32, ((h as f32) / scale).round().max(1.0) as u32);
    // Source span of output index i along a side of length n.
    let span = |i: u32, n: usize| {
        let a = (i as f32 * scale) as i32;
        let b = (((i + 1) as f32 * scale) as i32).clamp(a + 1, n as i32);
        (a.max(0) as usize, b.max(0) as usize)
    };
    let cols: Vec<(usize, usize)> = (0..ow).map(|ox| span(ox, w)).collect();
    // Dividing by a box's pixel count n as a multiply by 2^40 / n (rounded
    // up): exact here, as sums are at most 255 * n.
    let most = (0..oh).map(|oy| span(oy, h)).map(|(a, b)| b - a).max().unwrap_or(1) * cols.iter().map(|(a, b)| b - a).max().unwrap_or(1);
    let recip: Vec<u64> = (0..=most as u64).map(|n| (1u64 << 40).div_ceil(n.max(1))).collect();
    let mut rgb = vec![0u8; ow as usize * oh as usize * 3];
    // Four lanes (BGRA) per column so the row sums vectorise.
    let mut acc = vec![[0u32; 4]; w];
    for (oy, out) in rgb.chunks_exact_mut(ow as usize * 3).enumerate() {
        let (y0, y1) = span(oy as u32, h);
        acc.fill([0; 4]);
        for row in raw[y0 * w * 4..y1 * w * 4].chunks_exact(w * 4) {
            for (a, p) in acc.iter_mut().zip(row.as_chunks::<4>().0) {
                for k in 0..4 {
                    a[k] += p[k] as u32;
                }
            }
        }
        let rows = y1 - y0;
        for (o, &(x0, x1)) in out.as_chunks_mut::<3>().0.iter_mut().zip(&cols) {
            let mut s = [0u32; 4];
            for a in &acc[x0..x1] {
                for k in 0..4 {
                    s[k] += a[k];
                }
            }
            let m = recip[rows * (x1 - x0)];
            o[0] = ((s[2] as u64 * m) >> 40) as u8;
            o[1] = ((s[1] as u64 * m) >> 40) as u8;
            o[2] = ((s[0] as u64 * m) >> 40) as u8;
        }
    }
    (rgb, ow, oh)
}

/// How much of the screenshot a zoom shows (screenshot pixels), and the
/// close-up's longest side.
const ZOOM_SPAN: f32 = 200.0;
const ZOOM_SIDE: u32 = 800;

/// What a close-up of a frame shows: the screen rectangle to grab, and the
/// screenshot pixels it covers (left, top, right, bottom).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoomArea {
    pub rect: Rect,
    span: (f32, f32, f32, f32),
}

/// The part of the screen a close-up of `frame` around its pixel (x, y) shows.
pub fn zoom_area(frame: &Frame, x: f32, y: f32) -> ZoomArea {
    let (sw, sh) = ((frame.screen.right - frame.screen.left) as f32, (frame.screen.bottom - frame.screen.top) as f32);
    let (fx, fy) = (sw / frame.width as f32, sh / frame.height as f32);
    // The span in screenshot pixels, kept inside the screenshot.
    let half = ZOOM_SPAN / 2.0;
    let x0 = (x - half).clamp(0.0, (frame.width as f32 - ZOOM_SPAN).max(0.0));
    let y0 = (y - half * 0.75).clamp(0.0, (frame.height as f32 - ZOOM_SPAN * 0.75).max(0.0));
    let (x1, y1) = ((x0 + ZOOM_SPAN).min(frame.width as f32), (y0 + ZOOM_SPAN * 0.75).min(frame.height as f32));
    let rect = Rect {
        left: frame.screen.left + (x0 * fx) as i32,
        top: frame.screen.top + (y0 * fy) as i32,
        right: frame.screen.left + (x1 * fx) as i32,
        bottom: frame.screen.top + (y1 * fy) as i32,
    };
    ZoomArea { rect, span: (x0, y0, x1, y1) }
}

/// A sharp close-up from `raw`, the screen's pixels in `area.rect` (BGRA):
/// enlarged, with a fine grid labelled in the full screenshot's coordinates
/// (pixel actions keep using those). A PNG.
pub fn zoom_png(raw: &[u8], area: &ZoomArea) -> Result<Vec<u8>, png::EncodingError> {
    let rect = area.rect;
    let (w, h) = ((rect.right - rect.left).max(1), (rect.bottom - rect.top).max(1));
    let (x0, y0, x1, _) = area.span;
    // Enlarge (nearest pixel) to about ZOOM_SIDE.
    let k = (ZOOM_SIDE / w.max(h) as u32).max(1);
    let (ow, oh) = (w as u32 * k, h as u32 * k);
    let mut rgb = vec![0u8; (ow * oh * 3) as usize];
    if raw.len() >= (w * h * 4) as usize {
        for oy in 0..oh {
            for ox in 0..ow {
                let i = (((oy / k) as i32 * w + (ox / k) as i32) * 4) as usize;
                let o = ((oy * ow + ox) * 3) as usize;
                rgb[o] = raw[i + 2];
                rgb[o + 1] = raw[i + 1];
                rgb[o + 2] = raw[i];
            }
        }
    }
    // Close-up pixels per screenshot pixel.
    let scale = ow as f32 / (x1 - x0);
    crate::grid::draw_mapped(&mut rgb, ow, oh, (x0, y0), scale, ZOOM_GRID_STEP);
    encode(&rgb, ow, oh)
}

/// RGB pixels as a PNG, fast to encode (it's made every vision step).
pub fn encode(rgb: &[u8], w: u32, h: u32) -> Result<Vec<u8>, png::EncodingError> {
    let mut png = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc.write_header()?;
        writer.write_image_data(rgb)?;
    }
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The straightforward box filter `downscale` must match exactly.
    fn reference(raw: &[u8], w: i32, h: i32, side: u32) -> (Vec<u8>, u32, u32) {
        let scale = (w.max(h) as f32 / side as f32).max(1.0);
        let (ow, oh) = (((w as f32) / scale).round().max(1.0) as u32, ((h as f32) / scale).round().max(1.0) as u32);
        let mut rgb = vec![0u8; (ow * oh * 3) as usize];
        for oy in 0..oh {
            let y0 = (oy as f32 * scale) as i32;
            let y1 = (((oy + 1) as f32 * scale) as i32).clamp(y0 + 1, h);
            for ox in 0..ow {
                let x0 = (ox as f32 * scale) as i32;
                let x1 = (((ox + 1) as f32 * scale) as i32).clamp(x0 + 1, w);
                let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
                for y in y0..y1 {
                    for x in x0..x1 {
                        let i = ((y * w + x) * 4) as usize;
                        b += raw[i] as u32;
                        g += raw[i + 1] as u32;
                        r += raw[i + 2] as u32;
                        n += 1;
                    }
                }
                let o = ((oy * ow + ox) * 3) as usize;
                rgb[o] = (r / n) as u8;
                rgb[o + 1] = (g / n) as u8;
                rgb[o + 2] = (b / n) as u8;
            }
        }
        (rgb, ow, oh)
    }

    /// A busy synthetic screen (BGRA).
    fn screen(w: usize, h: usize) -> Vec<u8> {
        (0..w * h).flat_map(|i| [(i * 7) as u8, (i / w * 3) as u8, (i % w * 5 + i / w) as u8, 255]).collect()
    }

    #[test]
    fn downscale_matches_the_plain_box_filter() {
        for &(w, h, side) in &[(2560usize, 1440usize, 1024u32), (1003, 701, 1024), (1920, 1080, 1024), (333, 1200, 256), (7, 5, 1024)] {
            let raw = screen(w, h);
            assert_eq!(downscale(&raw, w, h, side), reference(&raw, w as i32, h as i32, side), "{w}x{h} -> {side}");
        }
    }

    #[test]
    fn maps_pixels_to_screen() {
        let f = Frame { png: Arc::from(Vec::new()), rgb: None, width: 1000, height: 500, screen: Rect { left: 100, top: 50, right: 600, bottom: 300 } };
        assert_eq!(f.to_screen(0.0, 0.0), (100, 50));
        assert_eq!(f.to_screen(500.0, 250.0), (350, 175));
    }

    #[test]
    fn a_frame_keeps_the_pixels_it_encoded() {
        let rect = Rect { left: 10, top: 20, right: 10 + 640, bottom: 20 + 360 };
        let f = frame_from_bgra(&screen(640, 360), rect, &[(Rect { left: 50, top: 60, right: 200, bottom: 120 }, 3)]).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(&f.png[..])).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        buf.truncate(info.buffer_size());
        assert_eq!((info.width, info.height), (f.width, f.height));
        assert_eq!(&buf[..], f.rgb.as_deref().unwrap());
    }

    #[test]
    fn a_close_up_covers_the_frames_neighbourhood() {
        let f = Frame { png: Arc::from(Vec::new()), rgb: None, width: 1024, height: 576, screen: Rect { left: 0, top: 0, right: 2560, bottom: 1440 } };
        let a = zoom_area(&f, 500.0, 300.0);
        assert_eq!(a.rect, Rect { left: 1000, top: 562, right: 1500, bottom: 937 });
        let raw = vec![128u8; ((a.rect.right - a.rect.left) * (a.rect.bottom - a.rect.top) * 4) as usize];
        assert!(zoom_png(&raw, &a).unwrap().starts_with(b"\x89PNG"));
    }

    /// Timing of a vision step's image work on a 2560x1440 screen:
    /// `cargo test -p wingsuit-core --release -- --ignored --nocapture vision_timing`.
    #[test]
    #[ignore]
    fn vision_timing() {
        let (w, h) = (2560usize, 1440usize);
        let raw = screen(w, h);
        let rect = Rect { left: 0, top: 0, right: w as i32, bottom: h as i32 };
        let marks: Vec<(Rect, usize)> = (0..60).map(|i| (Rect { left: 40 * i, top: 20 * i, right: 40 * i + 120, bottom: 20 * i + 40 }, i as usize)).collect();
        // Best of 20 (other work on the machine only adds).
        let time = |name: &str, f: &mut dyn FnMut()| {
            let best = (0..20)
                .map(|_| {
                    let t = std::time::Instant::now();
                    f();
                    t.elapsed().as_secs_f64() * 1000.0
                })
                .fold(f64::MAX, f64::min);
            eprintln!("{name}: {best:.2} ms");
        };
        time("reference box filter", &mut || drop(reference(&raw, w as i32, h as i32, 1024)));
        time("downscale", &mut || drop(downscale(&raw, w, h, 1024)));
        let (rgb, ow, oh) = downscale(&raw, w, h, 1024);
        time("png encode", &mut || drop(encode(&rgb, ow, oh).unwrap()));
        time("frame_from_bgra (marks, grid)", &mut || drop(frame_from_bgra(&raw, rect, &marks).unwrap()));
        let png = encode(&rgb, ow, oh).unwrap();
        eprintln!("png: {} KB", png.len() / 1024);
        time("png decode (x1)", &mut || {
            let mut reader = png::Decoder::new(std::io::Cursor::new(&png[..])).read_info().unwrap();
            let mut buf = vec![0; reader.output_buffer_size().unwrap()];
            reader.next_frame(&mut buf).unwrap();
        });
    }
}