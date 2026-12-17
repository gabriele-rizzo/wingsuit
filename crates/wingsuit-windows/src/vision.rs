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
use wingsuit_core::vision::{frame_from_bgra, zoom_area, zoom_png};
pub use wingsuit_core::vision::{Frame, GRID_STEP, MAX_SIDE, ZOOM_GRID_STEP, grid, max_side};

/// Capture `rect` of the screen (Wingsuit's own overlay windows are layered
/// and not included) and encode it as a PNG no larger than [`max_side`].
pub fn capture(rect: Rect) -> Result<Frame> {
    capture_marked(rect, &[])
}

/// [`capture`], with these elements (screen rectangles) outlined and tagged
/// with their ids.
pub fn capture_marked(rect: Rect, marks: &[(Rect, usize)]) -> Result<Frame> {
    Ok(grab(rect, |raw| frame_from_bgra(raw, rect, marks))??)
}

/// A sharp close-up of `frame` around its pixel (x, y): that part of the
/// screen at full resolution, enlarged, with a fine grid labelled in
/// `frame`'s coordinates (pixel actions keep using those).
pub fn zoom(frame: &Frame, x: f32, y: f32) -> Result<Vec<u8>> {
    let area = zoom_area(frame, x, y);
    Ok(grab(area.rect, |raw| zoom_png(raw, &area))??)
}

/// `f` of the screen's pixels in `rect` (BGRA, row-major), read in place
/// (no copy of the whole capture).
fn grab<T>(rect: Rect, f: impl FnOnce(&[u8]) -> T) -> Result<T> {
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
                let out = ok.then(|| f(std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize)));
                SelectObject(dc, old);
                let _ = DeleteObject(obj);
                out
            }
            Err(_) => None,
        };
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        result.context("capturing the screen")?
    };
    Ok(raw)
}

/// Left-button drag between two screen points, with the rests web canvases
/// need (see [`wingsuit_core::pointer`], shared with macOS).
pub fn drag(from: (i32, i32), to: (i32, i32)) -> Result<()> {
    use uiautomation::inputs::Mouse;
    use uiautomation::types::Point;
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT, SendInput};
    use wingsuit_core::pointer;
    let button = |flags: MOUSE_EVENT_FLAGS| {
        let input = INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: flags, ..Default::default() } } };
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
    };
    // move_time 0: one absolute SendInput move per call.
    let m = Mouse::new().move_time(0).interval(0);
    m.move_to(&Point::new(from.0, from.1))?;
    std::thread::sleep(pointer::BEFORE_DOWN);
    button(MOUSEEVENTF_LEFTDOWN);
    std::thread::sleep(pointer::AFTER_DOWN);
    let path = pointer::drag_path((from.0 as f64, from.1 as f64), (to.0 as f64, to.1 as f64));
    let moved = (|| -> Result<()> {
        for (x, y) in path {
            if crate::stop::requested() {
                anyhow::bail!("stopped by the user");
            }
            m.move_to(&Point::new(x.round() as i32, y.round() as i32))?;
            std::thread::sleep(pointer::STEP);
        }
        Ok(())
    })();
    std::thread::sleep(pointer::BEFORE_UP);
    // Always let go, even when stopped halfway.
    button(MOUSEEVENTF_LEFTUP);
    std::thread::sleep(pointer::AFTER_UP);
    moved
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
