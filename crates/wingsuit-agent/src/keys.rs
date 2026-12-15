//! Push-to-talk shortcuts: parsing what the user types ("right option",
//! "ctrl+space") and naming keys for display. Keys are Windows virtual-key
//! codes on every platform (that's how [`crate::Activation::ptt_keys`] is
//! stored); the macOS backend maps them (Alt = Option, Win = Command).

use anyhow::{Result, bail};

const MAC: bool = cfg!(target_os = "macos");

/// Parse a shortcut: keys joined with "+", e.g. "right option", "ctrl+space",
/// "f13". Modifiers take a side ("left"/"right", "l"/"r") or match either
/// side when given without one. Case, spaces, "-" and "_" don't matter.
pub fn parse_shortcut(text: &str) -> Result<Vec<u16>> {
    let mut keys = Vec::new();
    for part in text.split('+') {
        let token: String = part.chars().filter(|c| !matches!(c, ' ' | '-' | '_')).collect::<String>().to_lowercase();
        if token.is_empty() {
            bail!("empty key in shortcut \"{text}\"");
        }
        let vk = parse_key(&token).ok_or_else(|| anyhow::anyhow!("unknown key \"{}\" in shortcut \"{text}\"", part.trim()))?;
        if !keys.contains(&vk) {
            keys.push(vk);
        }
    }
    Ok(keys)
}

fn parse_key(t: &str) -> Option<u16> {
    // (generic, left, right) for modifiers. Win/Command has no generic code.
    let modifier = |base: &str| -> Option<(Option<u16>, u16, u16)> {
        Some(match base {
            "ctrl" | "control" | "ctl" => (Some(0x11), 0xA2, 0xA3),
            "shift" => (Some(0x10), 0xA0, 0xA1),
            "alt" | "option" | "opt" | "menu" => (Some(0x12), 0xA4, 0xA5),
            "win" | "windows" | "cmd" | "command" | "super" | "meta" => (None, 0x5B, 0x5C),
            _ => return None,
        })
    };
    if let Some((generic, left, _)) = modifier(t) {
        return Some(generic.unwrap_or(left));
    }
    for (prefix, right) in [("left", false), ("right", true), ("l", false), ("r", true)] {
        if let Some((_, l, r)) = t.strip_prefix(prefix).and_then(modifier) {
            return Some(if right { r } else { l });
        }
    }
    Some(match t {
        "space" => 0x20,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "enter" | "return" => 0x0D,
        "capslock" | "caps" => 0x14,
        "`" | "backtick" | "grave" => 0xC0,
        "mouse4" => 0x05,
        "mouse5" => 0x06,
        _ => {
            if let Some(n) = t.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()).filter(|n| (1..=24).contains(n)) {
                return Some(0x6F + n);
            }
            let mut chars = t.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_alphanumeric() => c.to_ascii_uppercase() as u16,
                _ => return None,
            }
        }
    })
}

/// Human name of a key, in this platform's words.
pub fn key_name(vk: u16) -> String {
    let side = |vk: u16, left: u16| if vk == left { "Left" } else { "Right" };
    match vk {
        0x10 => "Shift".into(),
        0x11 => if MAC { "Control" } else { "Ctrl" }.into(),
        0x12 => if MAC { "Option" } else { "Alt" }.into(),
        0xA0 | 0xA1 => format!("{} Shift", side(vk, 0xA0)),
        0xA2 | 0xA3 => format!("{} {}", side(vk, 0xA2), if MAC { "Control" } else { "Ctrl" }),
        0xA4 | 0xA5 => format!("{} {}", side(vk, 0xA4), if MAC { "Option" } else { "Alt" }),
        0x5B | 0x5C => format!("{} {}", side(vk, 0x5B), if MAC { "Command" } else { "Win" }),
        0x20 => "Space".into(),
        0x09 => "Tab".into(),
        0x14 => "Caps Lock".into(),
        0x1B => "Esc".into(),
        0x0D => if MAC { "Return" } else { "Enter" }.into(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => (vk as u8 as char).to_string(),
        0xC0 => "`".into(),
        0x05 => "Mouse 4".into(),
        0x06 => "Mouse 5".into(),
        other => format!("Key {other:#04x}"),
    }
}

/// "Right Ctrl + Space".
pub fn shortcut_label(keys: &[u16]) -> String {
    if keys.is_empty() {
        return "(none)".into();
    }
    keys.iter().map(|k| key_name(*k)).collect::<Vec<_>>().join(" + ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shortcuts() {
        assert_eq!(parse_shortcut("right option").unwrap(), vec![0xA5]);
        assert_eq!(parse_shortcut("Right-Alt").unwrap(), vec![0xA5]);
        assert_eq!(parse_shortcut("ralt").unwrap(), vec![0xA5]);
        assert_eq!(parse_shortcut("rctrl").unwrap(), vec![0xA3]);
        assert_eq!(parse_shortcut("ctrl+space").unwrap(), vec![0x11, 0x20]);
        assert_eq!(parse_shortcut("left cmd + shift + k").unwrap(), vec![0x5B, 0x10, 0x4B]);
        assert_eq!(parse_shortcut("cmd").unwrap(), vec![0x5B]);
        assert_eq!(parse_shortcut("F13").unwrap(), vec![0x7C]);
        assert_eq!(parse_shortcut("mouse4").unwrap(), vec![0x05]);
        assert_eq!(parse_shortcut("r").unwrap(), vec![0x52], "a bare r is the R key");
        assert!(parse_shortcut("hyper").is_err());
        assert!(parse_shortcut("ctrl+").is_err());
        assert!(parse_shortcut("f25").is_err());
    }

    #[test]
    fn labels_round_trip() {
        for s in ["right ctrl", "left shift + a", "f5", "space"] {
            let keys = parse_shortcut(s).unwrap();
            assert_eq!(parse_shortcut(&shortcut_label(&keys)).unwrap(), keys, "{s}");
        }
    }
}