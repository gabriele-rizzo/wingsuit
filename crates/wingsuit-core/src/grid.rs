//! Aids painted on screenshots for a vision model:
//! - a coordinate grid: faint lines every `step` pixels, labelled with their
//!   coordinate along the top and left edges, so it reads positions instead
//!   of estimating them (its first clicks landed 50-150 px off without);
//! - marks: known elements outlined with their #id in a tag, so it can act on
//!   what it sees by id instead of by pixels.

/// 3x5 bitmaps of the digits 0-9, one row per 3 bits.
const DIGITS: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b001, 0b001, 0b001],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
];
const LINE: [u8; 3] = [255, 0, 200];
const MARK: [u8; 3] = [20, 90, 220];
const SCALE: u32 = 2;

fn blend(rgb: &mut [u8], w: u32, h: u32, x: u32, y: u32, c: [u8; 3], a: f32) {
    if x < w && y < h {
        let i = ((y * w + x) * 3) as usize;
        for k in 0..3 {
            rgb[i + k] = (rgb[i + k] as f32 * (1.0 - a) + c[k] as f32 * a) as u8;
        }
    }
}

/// Width and height of a tag holding `n`.
fn tag_size(n: usize) -> (u32, u32) {
    (n.to_string().len() as u32 * 4 * SCALE + SCALE, 7 * SCALE)
}

/// `n` in `fg` digits on a `bg` box whose top-left is (x0, y0).
/// (text colour, box colour, box opacity)
type Style = ([u8; 3], [u8; 3], f32);

fn tag(rgb: &mut [u8], w: u32, h: u32, x0: u32, y0: u32, n: usize, (fg, bg, bg_alpha): Style) {
    let s = n.to_string();
    let (lw, lh) = tag_size(n);
    for y in y0..y0 + lh {
        for x in x0..x0 + lw {
            blend(rgb, w, h, x, y, bg, bg_alpha);
        }
    }
    for (k, ch) in s.bytes().enumerate() {
        let d = DIGITS[(ch - b'0') as usize];
        for (row, bits) in d.iter().enumerate() {
            for col in 0..3u32 {
                if bits & (0b100 >> col) != 0 {
                    for dy in 0..SCALE {
                        for dx in 0..SCALE {
                            blend(rgb, w, h, x0 + SCALE + (k as u32 * 4 + col) * SCALE + dx, y0 + SCALE + row as u32 * SCALE + dy, fg, 1.0);
                        }
                    }
                }
            }
        }
    }
}

/// Outline each element (left, top, right, bottom in image pixels) and tag it
/// with its id just above its top-left corner (inside, when there's no room).
pub fn marks(rgb: &mut [u8], w: u32, h: u32, marks: &[([i32; 4], usize)]) {
    if rgb.len() < (w * h * 3) as usize {
        return;
    }
    for &([l, t, r, b], id) in marks {
        let (l, t) = (l.max(0) as u32, t.max(0) as u32);
        let (r, b) = (r.clamp(0, w as i32 - 1) as u32, b.clamp(0, h as i32 - 1) as u32);
        if r <= l || b <= t {
            continue;
        }
        for x in l..=r {
            blend(rgb, w, h, x, t, MARK, 0.7);
            blend(rgb, w, h, x, b, MARK, 0.7);
        }
        for y in t..=b {
            blend(rgb, w, h, l, y, MARK, 0.7);
            blend(rgb, w, h, r, y, MARK, 0.7);
        }
        // Inside the top-left corner of anything tall enough to keep the tag
        // off its neighbours' text; above small things (icons) not to hide them.
        let (_, th) = tag_size(id);
        let y0 = if b - t >= th * 2 || t < th { t } else { t - th };
        tag(rgb, w, h, l, y0, id, ([255, 255, 255], MARK, 0.9));
    }
}

/// Paint the grid on an RGB image (`w` x `h`, row-major, 3 bytes a pixel).
pub fn draw(rgb: &mut [u8], w: u32, h: u32, step: u32) {
    draw_mapped(rgb, w, h, (0.0, 0.0), 1.0, step);
}

/// A grid for a close-up: image pixel (x, y) is coordinate `origin + (x, y) /
/// scale` of another image; lines every `step` of those coordinates, labelled
/// with them (so a zoomed view reads in the full screenshot's coordinates).
pub fn draw_mapped(rgb: &mut [u8], w: u32, h: u32, origin: (f32, f32), scale: f32, step: u32) {
    if step == 0 || scale <= 0.0 || rgb.len() < (w * h * 3) as usize {
        return;
    }
    // Image positions of the lines, with the coordinate each one stands for.
    let lines = |o: f32, len: u32| {
        let first = (o / step as f32).floor() as i64 + 1;
        (first..)
            .map(move |k| ((k * step as i64) as f32, k))
            .map(move |(c, _)| (((c - o) * scale).round() as i64, c as usize))
            .take_while(move |(p, _)| *p < len as i64)
            .filter(|(p, c)| *p > 0 && *c > 0)
            .collect::<Vec<_>>()
    };
    let (xs, ys) = (lines(origin.0, w), lines(origin.1, h));
    for &(x, _) in &xs {
        for y in 0..h {
            blend(rgb, w, h, x as u32, y, LINE, 0.35);
        }
    }
    for &(y, _) in &ys {
        for x in 0..w {
            blend(rgb, w, h, x, y as u32, LINE, 0.35);
        }
    }
    // Labels: "300" just right of the line at the top, just below it on the left.
    for &(x, c) in &xs {
        tag(rgb, w, h, x as u32 + 2, 2, c, (LINE, [255, 255, 255], 0.85));
    }
    for &(y, c) in &ys {
        tag(rgb, w, h, 2, y as u32 + 2, c, (LINE, [255, 255, 255], 0.85));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lines_every_step_and_nothing_else_far_from_them() {
        let (w, h) = (250u32, 120u32);
        let mut img = vec![0u8; (w * h * 3) as usize];
        super::draw(&mut img, w, h, 100);
        let px = |x: u32, y: u32| img[((y * w + x) * 3) as usize];
        assert!(px(100, 60) > 0 && px(200, 110) > 0 && px(50, 100) > 0);
        assert_eq!(px(150, 60), 0);
        assert_eq!(px(50, 50), 0);
    }

    #[test]
    fn a_close_up_grid_is_labelled_in_the_full_images_coordinates() {
        // A 4x close-up whose top-left is (195, 95) of the full screenshot:
        // the line for x = 200 is 20 px in, the next (210) 60 px in.
        let (w, h) = (100u32, 60u32);
        let mut img = vec![0u8; (w * h * 3) as usize];
        super::draw_mapped(&mut img, w, h, (195.0, 95.0), 4.0, 10);
        let px = |x: u32, y: u32| img[((y * w + x) * 3) as usize];
        assert!(px(20, 50) > 0 && px(60, 50) > 0 && px(50, 20) > 0);
        assert_eq!(px(40, 50), 0);
    }

    #[test]
    fn a_mark_outlines_its_element_and_tags_it_above() {
        let (w, h) = (200u32, 100u32);
        let mut img = vec![0u8; (w * h * 3) as usize];
        super::marks(&mut img, w, h, &[([40, 50, 120, 80], 7)]);
        let px = |x: u32, y: u32| img[((y * w + x) * 3 + 2) as usize];
        assert!(px(80, 50) > 0 && px(80, 80) > 0 && px(40, 65) > 0 && px(120, 65) > 0);
        assert_eq!(px(80, 65), 0);
        // A tall element gets its tag inside its top-left corner...
        assert!(px(43, 53) > 0);
        assert_eq!(px(150, 40), 0);
        // ...a small one above it.
        let mut img = vec![0u8; (w * h * 3) as usize];
        super::marks(&mut img, w, h, &[([40, 50, 60, 60], 7)]);
        assert!(img[((40 * w + 42) * 3 + 2) as usize] > 0);
    }
}
