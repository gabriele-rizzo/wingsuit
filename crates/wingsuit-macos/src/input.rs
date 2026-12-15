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
    let mut flags = CGEventFlags::CGEventFlagNull;
    let mut main = None;
    for k in keys {
        match k.to_lowercase().as_str() {
            "cmd" | "command" | "win" | "windows" | "super" | "meta" => flags |= CGEventFlags::CGEventFlagCommand,
            "ctrl" | "control" => flags |= CGEventFlags::CGEventFlagControl,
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
        "plus" => 0x18,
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
    fn key_names() {
        assert_eq!(keycode("A"), Some(0x00));
        assert_eq!(keycode("esc"), keycode("Escape"));
        assert_eq!(keycode("0"), Some(0x1D));
        assert_eq!(keycode("nope"), None);
    }
}