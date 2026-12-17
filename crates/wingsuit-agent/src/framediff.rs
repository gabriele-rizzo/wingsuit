//! Did a pixel action change anything on screen? Compares the screenshot sent
//! before the action with the next one, ignoring a small disc where the agent
//! cursor was drawn (only the dot: a highlight right next to it must count). A click on nothing (a miss) changes nothing, and a brain
//! that then says "done" is wrong.

use std::borrow::Cow;

use wingsuit_core::vision::Frame;

/// Pixels (in screenshot coordinates) that differ between two screenshots,
/// outside discs of `radius` around `ignore`. `None` when they can't be
/// compared (different sizes, undecodable): treat as changed.
pub fn changed_pixels(before: &Frame, after: &Frame, ignore: &[(f32, f32)], radius: f32) -> Option<usize> {
    if (before.width, before.height) != (after.width, after.height) {
        return None;
    }
    changed_rgb(&pixels(before)?, &pixels(after)?, before.width as usize, before.height as usize, ignore, radius)
}

/// Changed pixels between two RGB images of `w` x `h` (see [`changed_pixels`]).
pub fn changed_rgb(a: &[u8], b: &[u8], w: usize, h: usize, ignore: &[(f32, f32)], radius: f32) -> Option<usize> {
    if a.len() != w * h * 3 || b.len() != a.len() {
        return None;
    }
    let r2 = radius * radius;
    let mut changed = 0;
    for (i, (p, q)) in a.as_chunks::<3>().0.iter().zip(b.as_chunks::<3>().0).enumerate() {
        let differs = (0..3).any(|c| p[c].abs_diff(q[c]) > 24);
        if differs {
            let (x, y) = ((i % w) as f32, (i / w) as f32);
            if !ignore.iter().any(|&(px, py)| (x - px).powi(2) + (y - py).powi(2) <= r2) {
                changed += 1;
            }
        }
    }
    Some(changed)
}

/// Fewer changed pixels than this: "nothing happened" (a blinking caret or
/// an anti-aliasing flicker can change a few).
pub const UNCHANGED_BELOW: usize = 40;

/// A frame's RGB pixels: kept from the capture, or decoded from its PNG (a
/// backend that only has the PNG).
fn pixels(f: &Frame) -> Option<Cow<'_, [u8]>> {
    if let Some(rgb) = &f.rgb {
        return Some(Cow::Borrowed(rgb));
    }
    let (w, h, buf) = decode(&f.png)?;
    ((w, h) == (f.width as usize, f.height as usize)).then_some(Cow::Owned(buf))
}

/// RGB pixels of a PNG (RGBA drops its alpha).
fn decode(png_bytes: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png_bytes)).read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    buf.truncate(info.buffer_size());
    let (w, h) = (info.width as usize, info.height as usize);
    let bpp = buf.len() / (w * h).max(1);
    match bpp {
        3 => Some((w, h, buf)),
        4 => Some((w, h, buf.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wingsuit_core::Rect;

    fn rgb_of(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).flat_map(|(x, y)| f(x, y)).collect()
    }

    fn frame(w: u32, h: u32, rgb: Vec<u8>, keep_rgb: bool) -> Frame {
        let png = wingsuit_core::vision::encode(&rgb, w, h).unwrap();
        Frame { png: png.into(), rgb: keep_rgb.then(|| Arc::from(rgb)), width: w, height: h, screen: Rect { left: 0, top: 0, right: w as i32, bottom: h as i32 } }
    }

    #[test]
    fn a_miss_changes_nothing_but_the_cursor() {
        // Frames with their pixels, and PNG-only ones (decoded to compare).
        for keep in [true, false] {
            let before = frame(100, 80, rgb_of(100, 80, |_, _| [255, 255, 255]), keep);
            // Only the agent cursor appeared at (50, 40): ignored.
            let cursor = frame(100, 80, rgb_of(100, 80, |x, y| if (x as i32 - 50).pow(2) + (y as i32 - 40).pow(2) < 64 { [0, 0, 0] } else { [255, 255, 255] }), keep);
            assert_eq!(changed_pixels(&before, &cursor, &[(50.0, 40.0)], 12.0), Some(0));
            // A selection ring elsewhere is a change.
            let ring = frame(100, 80, rgb_of(100, 80, |x, y| if (10..30).contains(&x) && (10..30).contains(&y) { [240, 164, 0] } else { [255, 255, 255] }), keep);
            assert!(changed_pixels(&before, &ring, &[(50.0, 40.0)], 12.0).unwrap() >= UNCHANGED_BELOW);
            assert_eq!(changed_pixels(&before, &ring, &[(50.0, 40.0)], 12.0), changed_pixels(&before, &frame(100, 80, rgb_of(100, 80, |x, y| if (10..30).contains(&x) && (10..30).contains(&y) { [240, 164, 0] } else { [255, 255, 255] }), !keep), &[(50.0, 40.0)], 12.0));
            // Different sizes can't be compared.
            assert_eq!(changed_pixels(&before, &frame(90, 80, rgb_of(90, 80, |_, _| [255, 255, 255]), keep), &[], 12.0), None);
        }
    }

    /// A vision step's frame comparison, 1024x576: decoding both PNGs (as
    /// before frames kept their pixels) against comparing the kept pixels.
    /// `cargo test -p wingsuit-agent --release -- --ignored --nocapture framediff_timing`.
    #[test]
    #[ignore]
    fn framediff_timing() {
        let (w, h) = (1024u32, 576u32);
        let a = rgb_of(w, h, |x, y| [(x * 7) as u8, (y * 3) as u8, (x ^ y) as u8]);
        let b = rgb_of(w, h, |x, y| if x < 300 && y < 200 { [0, 0, 0] } else { [(x * 7) as u8, (y * 3) as u8, (x ^ y) as u8] });
        let best = |f: &mut dyn FnMut()| {
            (0..20)
                .map(|_| {
                    let t = std::time::Instant::now();
                    f();
                    t.elapsed().as_secs_f64() * 1000.0
                })
                .fold(f64::MAX, f64::min)
        };
        let (pa, pb) = (frame(w, h, a.clone(), false), frame(w, h, b.clone(), false));
        let (ra, rb) = (frame(w, h, a, true), frame(w, h, b, true));
        let ignore = [(500.0, 300.0)];
        eprintln!("decoding PNGs: {:.2} ms", best(&mut || {
            std::hint::black_box(changed_pixels(&pa, &pb, &ignore, 12.0));
        }));
        eprintln!("kept pixels: {:.2} ms", best(&mut || {
            std::hint::black_box(changed_pixels(&ra, &rb, &ignore, 12.0));
        }));
    }
}