//! The app's settings, saved as JSON in %APPDATA%\wingsuit\settings.json.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use wingsuit_agent::{Activation, AgentConfig};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// Onboarding finished: start straight to the tray.
    pub onboarded: bool,
    pub activation: Activation,
    pub agent: AgentConfig,
}

fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("wingsuit").join("settings.json")
}

impl AppSettings {
    pub fn load() -> Self {
        std::fs::read_to_string(path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save(&self) {
        let p = path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(p, s);
        }
    }
}
