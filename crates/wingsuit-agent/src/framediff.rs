//! Did a pixel action change anything on screen? Compares the screenshot sent
//! before the action with the next one, ignoring a small disc where the agent
//! cursor was drawn (only the dot: a highlight right next to it must count). A click on nothing (a miss) changes nothing, and a brain
//! that then says "done" is wrong.

/// Pixels (in screenshot coordinates) that differ between two PNG
/// screenshots, outside discs of `radius` around `ignore`. `None` when they
/// can't be compared (different sizes, undecodable): treat as changed.
pub fn changed_pixels(before: &[u8], after: &[u8], ignore: &[(f32, f32)], radius: f32) -> Option<usize> {
    let (w, h, a) = decode(before)?;
    let (w2, h2, b) = decode(after)?;
    if (w, h) != (w2, h2) || a.len() != b.len() {
        return None;
    }
    let bpp = a.len() / (w * h).max(1);
    if bpp < 3 {
        return None;
    }
    let r2 = radius * radius;
    let mut changed = 0;
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * bpp;
            let differs = (0..3).any(|c| a[i + c].abs_diff(b[i + c]) > 24);
            if differs && !ignore.iter().any(|&(px, py)| (x as f32 - px).powi(2) + (y as f32 - py).powi(2) <= r2) {
                changed += 1;
            }
        }
    }
    Some(changed)
}

/// Fewer changed pixels than this: "nothing happened" (a blinking caret or
/// an anti-aliasing flicker can change a few).
pub const UNCHANGED_BELOW: usize = 40;

fn decode(png_bytes: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png_bytes)).read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    buf.truncate(info.buffer_size());
    Some((info.width as usize, info.height as usize, buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_of(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut wr = enc.write_header().unwrap();
            let data: Vec<u8> = (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).flat_map(|(x, y)| f(x, y)).collect();
            wr.write_image_data(&data).unwrap();
        }
        out
    }

    #[test]
    fn a_miss_changes_nothing_but_the_cursor() {
        let before = png_of(100, 80, |_, _| [255, 255, 255]);
        // Only the agent cursor appeared at (50, 40): ignored.
        let cursor = png_of(100, 80, |x, y| if (x as i32 - 50).pow(2) + (y as i32 - 40).pow(2) < 64 { [0, 0, 0] } else { [255, 255, 255] });
        assert_eq!(changed_pixels(&before, &cursor, &[(50.0, 40.0)], 12.0), Some(0));
        // A selection ring elsewhere is a change.
        let ring = png_of(100, 80, |x, y| if (10..30).contains(&x) && (10..30).contains(&y) { [240, 164, 0] } else { [255, 255, 255] });
        assert!(changed_pixels(&before, &ring, &[(50.0, 40.0)], 12.0).unwrap() >= UNCHANGED_BELOW);
        // Different sizes can't be compared.
        assert_eq!(changed_pixels(&before, &png_of(90, 80, |_, _| [255, 255, 255]), &[], 12.0), None);
    }
}