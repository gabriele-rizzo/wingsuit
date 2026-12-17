//! A coordinate grid painted on screenshots: faint lines every `step` pixels,
//! labelled with their coordinate along the top and left edges, so a vision
//! model can read positions instead of estimating them (its first clicks
//! landed 50-150 px off on a plain screenshot).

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
const SCALE: u32 = 2;

/// Paint the grid on an RGB image (`w` x `h`, row-major, 3 bytes a pixel).
pub fn draw(rgb: &mut [u8], w: u32, h: u32, step: u32) {
    if step == 0 || rgb.len() < (w * h * 3) as usize {
        return;
    }
    let mut blend = |x: u32, y: u32, c: [u8; 3], a: f32| {
        if x < w && y < h {
            let i = ((y * w + x) * 3) as usize;
            for k in 0..3 {
                rgb[i + k] = (rgb[i + k] as f32 * (1.0 - a) + c[k] as f32 * a) as u8;
            }
        }
    };
    for x in (step..w).step_by(step as usize) {
        for y in 0..h {
            blend(x, y, LINE, 0.35);
        }
    }
    for y in (step..h).step_by(step as usize) {
        for x in 0..w {
            blend(x, y, LINE, 0.35);
        }
    }
    // Labels: "300" just right of the line at the top, just below it on the left.
    let mut label = |x0: u32, y0: u32, n: u32| {
        let s = n.to_string();
        let (lw, lh) = (s.len() as u32 * 4 * SCALE + SCALE, 7 * SCALE);
        for y in y0..y0 + lh {
            for x in x0..x0 + lw {
                blend(x, y, [255, 255, 255], 0.85);
            }
        }
        for (k, ch) in s.bytes().enumerate() {
            let d = DIGITS[(ch - b'0') as usize];
            for (row, bits) in d.iter().enumerate() {
                for col in 0..3u32 {
                    if bits & (0b100 >> col) != 0 {
                        for dy in 0..SCALE {
                            for dx in 0..SCALE {
                                blend(x0 + SCALE + (k as u32 * 4 + col) * SCALE + dx, y0 + SCALE + row as u32 * SCALE + dy, LINE, 1.0);
                            }
                        }
                    }
                }
            }
        }
    };
    for x in (step..w).step_by(step as usize) {
        label(x + 2, 2, x);
    }
    for y in (step..h).step_by(step as usize) {
        label(2, y + 2, y);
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
}
