//! Synthetic keyboard and mouse input (Quartz events).

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;

fn source() -> Result<CGEventSource> {
    CGEventSource::new(CGEventSourceStateID::HIDSystemState).map_err(|_| anyhow!("can't create an input event source"))
}

/// A key combination: `["cmd","shift","s"]`, sent to the app with process
/// id `pid` only (never to whatever else is in front). Windows-style names
/// work too (`win`/`super` = Command, `alt` = Option).
pub fn key_combo(pid: i32, keys: &[String]) -> Result<()> {
    let keys = mac_shortcut(keys);
    let keys = &keys[..];
    let mut flags = CGEventFlags::CGEventFlagNull;
    let mut main = None;
    for k in keys {
        match k.to_lowercase().as_str() {
            "cmd" | "command" | "win" | "windows" | "super" | "meta" => flags |= CGEventFlags::CGEventFlagCommand,
            "control" | "ctrl" => flags |= CGEventFlags::CGEventFlagControl,
            "alt" | "option" | "opt" => flags |= CGEventFlags::CGEventFlagAlternate,
            "shift" => flags |= CGEventFlags::CGEventFlagShift,
            other => {
                if main.is_some() {
                    bail!("more than one non-modifier key in {keys:?}");
                }
                main = Some(keycode(other).ok_or_else(|| anyhow!("unknown key \"{other}\""))?);
            }
        }
    }
    let code = main.ok_or_else(|| anyhow!("no key to press in {keys:?}"))?;
    press(pid, code, flags)
}

/// Windows shortcuts (what the reflex layer and many model replies use) ->
/// their Mac equivalents: Ctrl becomes Command, Alt+Left/Right is Back and
/// Forward, F5 reloads, Ctrl+Y redoes. Combos that already name Command are
/// left alone (their Ctrl stays Control).
pub fn mac_shortcut(keys: &[String]) -> Vec<String> {
    let lower: Vec<String> = keys.iter().map(|k| k.to_lowercase()).collect();
    let has = |k: &str| lower.iter().any(|x| x == k);
    let s = |v: &[&str]| v.iter().map(|k| k.to_string()).collect::<Vec<_>>();
    if has("cmd") || has("command") || has("super") || has("meta") {
        return lower;
    }
    let combo: Vec<&str> = lower.iter().map(String::as_str).collect();
    match combo.as_slice() {
        ["alt", "left"] => return s(&["cmd", "["]),
        ["alt", "right"] => return s(&["cmd", "]"]),
        ["f5"] | ["ctrl", "r"] => return s(&["cmd", "r"]),
        ["ctrl", "y"] => return s(&["cmd", "shift", "z"]),
        ["alt", "f4"] => return s(&["cmd", "q"]),
        ["alt", "tab"] => return s(&["cmd", "tab"]),
        ["ctrl", "home"] => return s(&["cmd", "up"]),
        ["ctrl", "end"] => return s(&["cmd", "down"]),
        _ => {}
    }
    lower.into_iter().map(|k| if k == "ctrl" || k == "control" || k == "win" || k == "windows" { "cmd".to_string() } else { k }).collect()
}

fn press(pid: i32, code: u16, flags: CGEventFlags) -> Result<()> {
    for down in [true, false] {
        let e = CGEvent::new_keyboard_event(source()?, code, down).map_err(|_| anyhow!("can't create a key event"))?;
        e.set_flags(flags);
        e.post_to_pid(pid);
        std::thread::sleep(Duration::from_millis(4));
    }
    std::thread::sleep(Duration::from_millis(20));
    Ok(())
}

/// Type text into the focused element of the app with process id `pid`.
pub fn type_text(pid: i32, text: &str) -> Result<()> {
    let mut chunk = String::new();
    let flush = |chunk: &mut String| -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        // Quartz takes up to ~20 UTF-16 units per event.
        let units: Vec<u16> = chunk.encode_utf16().collect();
        for part in units.chunks(20) {
            // Typing a page takes seconds: honour the stop button between chunks.
            if crate::stop::requested() {
                bail!("stopped by the user");
            }
            for down in [true, false] {
                let e = CGEvent::new_keyboard_event(source()?, 0, down).map_err(|_| anyhow!("can't create a key event"))?;
                e.set_string_from_utf16_unchecked(part);
                e.post_to_pid(pid);
            }
            std::thread::sleep(Duration::from_millis(6));
        }
        chunk.clear();
        Ok(())
    };
    for c in text.chars() {
        match c {
            '\n' => {
                flush(&mut chunk)?;
                if crate::stop::requested() {
                    bail!("stopped by the user");
                }
                press(pid, KEY_RETURN, CGEventFlags::CGEventFlagNull)?;
            }
            '\t' => {
                flush(&mut chunk)?;
                press(pid, KEY_TAB, CGEventFlags::CGEventFlagNull)?;
            }
            '\r' => {}
            c => chunk.push(c),
        }
    }
    flush(&mut chunk)?;
    // Events posted to a process are delivered asynchronously: give the
    // last ones time to arrive before anything else (or exit) happens.
    std::thread::sleep(Duration::from_millis(40));
    Ok(())
}

#[derive(Clone, Copy)]
pub enum Button {
    Left,
    Right,
}

/// Click at a screen point (global display coordinates, points).
pub fn click(x: f64, y: f64, button: Button, count: i64) -> Result<()> {
    let p = CGPoint::new(x, y);
    let (down, up, b) = match button {
        Button::Left => (CGEventType::LeftMouseDown, CGEventType::LeftMouseUp, CGMouseButton::Left),
        Button::Right => (CGEventType::RightMouseDown, CGEventType::RightMouseUp, CGMouseButton::Right),
    };
    move_to(x, y)?;
    for n in 1..=count {
        for t in [down, up] {
            let e = CGEvent::new_mouse_event(source()?, t, p, b).map_err(|_| anyhow!("can't create a mouse event"))?;
            e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, n);
            e.post(CGEventTapLocation::HID);
        }
        std::thread::sleep(Duration::from_millis(12));
    }
    Ok(())
}

/// How far one wheel notch scrolls.
const PIXELS_PER_NOTCH: i32 = 100;

/// Mouse wheel at a point: positive notches scroll up.
pub fn scroll(x: f64, y: f64, notches: i32) -> Result<()> {
    use core_graphics::event::ScrollEventUnit;
    move_to(x, y)?;
    // In pixels: Chromium browsers (Helium, Chrome) ignore posted line
    // scrolls entirely. 100 px a notch, like a Windows wheel notch (3 lines).
    let e = CGEvent::new_scroll_event(source()?, ScrollEventUnit::PIXEL, 1, notches * PIXELS_PER_NOTCH, 0, 0).map_err(|_| anyhow!("can't create a scroll event"))?;
    e.post(CGEventTapLocation::HID);
    std::thread::sleep(Duration::from_millis(30));
    Ok(())
}

/// Press at one point, move in steps, release at another, with the rests
/// web canvases need (see [`wingsuit_core::pointer`], shared with Windows).
pub fn drag(from: (f64, f64), to: (f64, f64)) -> Result<()> {
    use wingsuit_core::pointer;
    let ev = |t: CGEventType, x: f64, y: f64| -> Result<()> {
        let e = CGEvent::new_mouse_event(source()?, t, CGPoint::new(x, y), CGMouseButton::Left).map_err(|_| anyhow!("can't create a mouse event"))?;
        // A single press (Chromium reads the click count off every event).
        e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, 1);
        e.post(CGEventTapLocation::HID);
        Ok(())
    };
    move_to(from.0, from.1)?;
    std::thread::sleep(pointer::BEFORE_DOWN);
    ev(CGEventType::LeftMouseDown, from.0, from.1)?;
    std::thread::sleep(pointer::AFTER_DOWN);
    let moved = (|| -> Result<()> {
        for (x, y) in pointer::drag_path(from, to) {
            if crate::stop::requested() {
                bail!("stopped by the user");
            }
            ev(CGEventType::LeftMouseDragged, x, y)?;
            std::thread::sleep(pointer::STEP);
        }
        Ok(())
    })();
    std::thread::sleep(pointer::BEFORE_UP);
    // Always let go, even when stopped halfway.
    let up = ev(CGEventType::LeftMouseUp, to.0, to.1);
    std::thread::sleep(pointer::AFTER_UP);
    moved.and(up)
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
}

/// Where the mouse pointer is (global display points, top-left origin).
pub fn mouse_location() -> Option<(f64, f64)> {
    let e = CGEvent::new(source().ok()?).ok()?;
    let p = e.location();
    Some((p.x, p.y))
}

/// Whether a key (macOS key code) is held right now. Polling, no event tap.
pub fn key_held(code: u16) -> bool {
    // 1 = kCGEventSourceStateHIDSystemState: the hardware state.
    unsafe { CGEventSourceKeyState(1, code) }
}

/// Windows virtual-key code (how push-to-talk shortcuts are stored) ->
/// macOS key code. Win = Command, Alt = Option.
pub fn vk_to_keycode(vk: u16) -> Option<u16> {
    Some(match vk {
        0xA0 | 0x10 => 0x38, // shift
        0xA1 => 0x3C,
        0xA2 | 0x11 => 0x3B, // control
        0xA3 => 0x3E,
        0xA4 | 0x12 => 0x3A, // option
        0xA5 => 0x3D,
        0x5B => 0x37, // command
        0x5C => 0x36,
        0x20 => 0x31,
        0x1B => 0x35,
        0x0D => KEY_RETURN,
        0x09 => KEY_TAB,
        0x70..=0x7B => keycode(&format!("f{}", vk - 0x6F))?,
        0x30..=0x39 | 0x41..=0x5A => keycode(&char::from(vk as u8).to_string())?,
        _ => return None,
    })
}

/// All of these Windows virtual-key codes are held right now.
pub fn keys_down(vks: &[u16]) -> bool {
    !vks.is_empty() && vks.iter().all(|vk| vk_to_keycode(*vk).is_some_and(key_held))
}

pub fn move_to(x: f64, y: f64) -> Result<()> {
    let e = CGEvent::new_mouse_event(source()?, CGEventType::MouseMoved, CGPoint::new(x, y), CGMouseButton::Left)
        .map_err(|_| anyhow!("can't create a mouse event"))?;
    e.post(CGEventTapLocation::HID);
    std::thread::sleep(Duration::from_millis(10));
    Ok(())
}

const KEY_RETURN: u16 = 0x24;
const KEY_TAB: u16 = 0x30;

/// macOS virtual key code for a key name (US layout positions).
pub fn keycode(name: &str) -> Option<u16> {
    let k = name.to_lowercase();
    if k.chars().count() == 1 {
        let c = k.chars().next()?;
        return Some(match c {
            'a' => 0x00, 's' => 0x01, 'd' => 0x02, 'f' => 0x03, 'h' => 0x04, 'g' => 0x05, 'z' => 0x06, 'x' => 0x07,
            'c' => 0x08, 'v' => 0x09, 'b' => 0x0B, 'q' => 0x0C, 'w' => 0x0D, 'e' => 0x0E, 'r' => 0x0F, 'y' => 0x10,
            't' => 0x11, '1' => 0x12, '2' => 0x13, '3' => 0x14, '4' => 0x15, '6' => 0x16, '5' => 0x17, '=' | '+' => 0x18,
            '9' => 0x19, '7' => 0x1A, '-' | '_' => 0x1B, '8' => 0x1C, '0' => 0x1D, ']' => 0x1E, 'o' => 0x1F, 'u' => 0x20,
            '[' => 0x21, 'i' => 0x22, 'p' => 0x23, 'l' => 0x25, 'j' => 0x26, '\'' => 0x27, 'k' => 0x28, ';' => 0x29,
            '\\' => 0x2A, ',' => 0x2B, '/' => 0x2C, 'n' => 0x2D, 'm' => 0x2E, '.' => 0x2F, '`' => 0x32, ' ' => 0x31,
            '*' => 0x43,
            _ => return None,
        });
    }
    Some(match k.as_str() {
        "enter" | "return" => KEY_RETURN,
        "tab" => KEY_TAB,
        "space" => 0x31,
        "backspace" | "back" | "delete" | "del" => 0x33,
        "forwarddelete" | "forward_delete" => 0x75,
        "escape" | "esc" => 0x35,
        "home" => 0x73,
        "end" => 0x77,
        "pageup" | "page_up" | "pgup" => 0x74,
        "pagedown" | "page_down" | "pgdn" => 0x79,
        "left" => 0x7B,
        "right" => 0x7C,
        "down" => 0x7D,
        "up" => 0x7E,
        "plus" | "equal" | "equals" => 0x18,
        "minus" => 0x1B,
        "f1" => 0x7A, "f2" => 0x78, "f3" => 0x63, "f4" => 0x76, "f5" => 0x60, "f6" => 0x61,
        "f7" => 0x62, "f8" => 0x64, "f9" => 0x65, "f10" => 0x6D, "f11" => 0x67, "f12" => 0x6F,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::keycode;

    #[test]
    fn windows_shortcuts_become_mac_ones() {
        use super::mac_shortcut;
        let v = |k: &[&str]| k.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(mac_shortcut(&v(&["ctrl", "c"])), v(&["cmd", "c"]));
        assert_eq!(mac_shortcut(&v(&["alt", "left"])), v(&["cmd", "["]));
        assert_eq!(mac_shortcut(&v(&["f5"])), v(&["cmd", "r"]));
        assert_eq!(mac_shortcut(&v(&["cmd", "ctrl", "f"])), v(&["cmd", "ctrl", "f"]));
        assert_eq!(mac_shortcut(&v(&["enter"])), v(&["enter"]));
    }

    #[test]
    fn push_to_talk_keys_map() {
        use super::vk_to_keycode;
        assert_eq!(vk_to_keycode(0xA5), Some(0x3D)); // right option
        assert_eq!(vk_to_keycode(0x41), keycode("a"));
        assert_eq!(vk_to_keycode(0x73), keycode("f4"));
        assert_eq!(vk_to_keycode(0xFF), None);
    }

    #[test]
    fn key_names() {
        assert_eq!(keycode("A"), Some(0x00));
        assert_eq!(keycode("esc"), keycode("Escape"));
        assert_eq!(keycode("0"), Some(0x1D));
        assert_eq!(keycode("nope"), None);
    }
}