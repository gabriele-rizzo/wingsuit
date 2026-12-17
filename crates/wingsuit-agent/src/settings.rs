//! Settings shared by the desktop app and the CLI: one JSON file,
//! `settings.json` in Wingsuit's data folder. The app owns most of it; the CLI
//! reads the push-to-talk shortcut from it and can change just that.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::Activation;

/// `%APPDATA%\wingsuit` on Windows, `~/Library/Application Support/wingsuit`
/// on macOS, `$XDG_CONFIG_HOME/wingsuit` (or `~/.config/wingsuit`) elsewhere.
pub fn dir() -> PathBuf {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let base = if cfg!(windows) {
        env("APPDATA")
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Application Support"))
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))
    };
    base.unwrap_or_else(std::env::temp_dir).join("wingsuit")
}

pub fn path() -> PathBuf {
    dir().join("settings.json")
}

fn read() -> Value {
    std::fs::read_to_string(path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}))
}

/// The saved activation settings (push-to-talk shortcut, wake word), or the defaults.
pub fn activation() -> Activation {
    read().get("activation").cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
}

/// The speech languages saved in the settings (the app's `agent.language`
/// and `agent.languages`), comma-separated, main one first; `None`: the
/// system language (macOS) or automatic (Parakeet).
pub fn speech_languages() -> Option<String> {
    read().get("agent").cloned().and_then(|v| serde_json::from_value::<crate::AgentConfig>(v).ok()).and_then(|a| a.speech_languages())
}

/// Save the push-to-talk shortcut, keeping everything else in the file.
pub fn save_ptt_keys(keys: &[u16]) -> Result<()> {
    let mut v = read();
    if !v.is_object() {
        v = json!({});
    }
    let act = v.as_object_mut().expect("object").entry("activation").or_insert_with(|| json!({}));
    if !act.is_object() {
        *act = json!({});
    }
    act["ptt_keys"] = json!(keys);
    let p = path();
    std::fs::create_dir_all(dir()).with_context(|| format!("creating {}", dir().display()))?;
    std::fs::write(&p, serde_json::to_string_pretty(&v)?).with_context(|| format!("writing {}", p.display()))
}