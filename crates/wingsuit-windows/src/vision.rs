//! Vision: a screenshot of the target window for the model, and the mapping
//! from screenshot pixels back to screen coordinates for pixel actions.
//!
//! Used when the accessibility tree can't describe the app (custom-drawn UIs
//! such as games, canvases, 3D tools) or when the model asks to `look`.

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
};

use wingsuit_core::Rect;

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

/// Paint a labelled coordinate grid on screenshots (off: `WINGSUIT_VISION_GRID=0`).
/// Vision evals, first clicks that missed: blue square 4/4 without it, 1/2
/// with it; 12/12 tasks passed with it.
pub fn grid() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WINGSUIT_VISION_GRID").is_none_or(|v| v != "0"))
}

/// A screenshot plus how its pixels map to the screen.
#[derive(Debug, Clone)]
pub struct Frame {
    pub png: Vec<u8>,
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

/// Capture `rect` of the screen (Wingsuit's own overlay windows are layered
/// and not included) and encode it as a PNG no larger than [`max_side`].
pub fn capture(rect: Rect) -> Result<Frame> {
    capture_marked(rect, &[])
}

/// [`capture`], with these elements (screen rectangles) outlined and tagged
/// with their ids.
pub fn capture_marked(rect: Rect, marks: &[(Rect, usize)]) -> Result<Frame> {
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    if w <= 0 || h <= 0 {
        bail!("window has no visible area");
    }
    let raw = unsafe {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let dib = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0);
        let result = match dib {
            Ok(dib) => {
                let obj: HGDIOBJ = dib.into();
                let old = SelectObject(dc, obj);
                let ok = BitBlt(dc, 0, 0, w, h, Some(screen), rect.left, rect.top, SRCCOPY).is_ok();
                let px = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
                SelectObject(dc, old);
                let _ = DeleteObject(obj);
                ok.then_some(px)
            }
            Err(_) => None,
        };
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        result.context("capturing the screen")?
    };

    // Downscale (box filter) to fit max_side(), BGRA -> RGB.
    let scale = (w.max(h) as f32 / max_side() as f32).max(1.0);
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
    if !marks.is_empty() {
        let (sx, sy) = (ow as f32 / w as f32, oh as f32 / h as f32);
        let px: Vec<([i32; 4], usize)> = marks
            .iter()
            .map(|(r, id)| {
                let f = |x: i32, left: i32, s: f32| ((x - left) as f32 * s).round() as i32;
                ([f(r.left, rect.left, sx), f(r.top, rect.top, sy), f(r.right, rect.left, sx), f(r.bottom, rect.top, sy)], *id)
            })
            .collect();
        wingsuit_core::grid::marks(&mut rgb, ow, oh, &px);
    }
    if grid() {
        wingsuit_core::grid::draw(&mut rgb, ow, oh, GRID_STEP);
    }
    let mut png = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png, ow, oh);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc.write_header()?;
        writer.write_image_data(&rgb)?;
    }
    Ok(Frame { png, width: ow, height: oh, screen: rect })
}

/// Mouse wheel at a screen point: positive = scroll up, negative = down (notches).
pub fn wheel(x: i32, y: i32, notches: i32) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput};
    uiautomation::inputs::Mouse::set_cursor_pos(&uiautomation::types::Point::new(x, y))?;
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { mouseData: (notches * 120) as u32, dwFlags: MOUSEEVENTF_WHEEL, ..Default::default() } },
    };
    unsafe {
        SendInput(&[input], size_of::<INPUT>() as i32);
    }
    Ok(())
}
