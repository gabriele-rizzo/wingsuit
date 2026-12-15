//! Launching apps by name: everything in the Start menu (desktop and Store
//! apps), found with fuzzy matching and started through the shell.

use std::os::windows::process::CommandExt;
use std::sync::{Mutex, OnceLock};

use anyhow::{Result, anyhow};

/// Don't flash a console window for helper processes.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct App {
    pub name: String,
    /// Shell AppUserModelID: launchable as shell:AppsFolder\<id>.
    pub id: String,
}

static APPS: OnceLock<Mutex<Vec<App>>> = OnceLock::new();

/// Load the Start menu app list (~0.4 s); cached afterwards.
pub fn refresh() {
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", "Get-StartApps | Select-Object Name, AppID | ConvertTo-Json -Compress"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let mut apps = Vec::new();
    if let Ok(o) = out
        && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&o.stdout)
    {
        let items = if v.is_array() { v.as_array().cloned().unwrap_or_default() } else { vec![v] };
        for it in items {
            if let (Some(n), Some(id)) = (it["Name"].as_str(), it["AppID"].as_str()) {
                apps.push(App { name: n.to_string(), id: id.to_string() });
            }
        }
    }
    *APPS.get_or_init(|| Mutex::new(Vec::new())).lock().unwrap() = apps;
}

pub fn list() -> Vec<App> {
    let cell = APPS.get_or_init(|| Mutex::new(Vec::new()));
    if cell.lock().unwrap().is_empty() {
        refresh();
    }
    cell.lock().unwrap().clone()
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric() || *c == ' ').collect::<String>().to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != *cb)).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Best app for a spoken name ("chrome" -> Google Chrome), if the match is clear.
pub fn find(query: &str) -> Option<App> {
    let q = norm(query);
    if q.len() < 2 {
        return None;
    }
    let apps = list();
    let score = |a: &App| -> Option<u32> {
        let n = norm(&a.name);
        if n == q {
            Some(0)
        } else if n.split(' ').any(|w| w == q) {
            Some(1) // "chrome" in "google chrome"
        } else if n.starts_with(&q) {
            Some(2)
        } else if q.len() >= 4 && n.contains(&q) {
            Some(3)
        } else if q.len() >= 5 && edit_distance(&n, &q) <= 2 {
            Some(4)
        } else {
            None
        }
    };
    let mut best: Vec<(u32, &App)> = apps.iter().filter_map(|a| score(a).map(|s| (s, a))).collect();
    // Best score first, shorter names first (the app over its "Uninstall X" helper).
    best.sort_by_key(|(s, a)| (*s, a.name.len()));
    best.first().map(|(_, a)| (*a).clone())
}

/// Start an app.
pub fn launch(app: &App) -> Result<()> {
    std::process::Command::new("explorer.exe")
        .arg(format!("shell:AppsFolder\\{}", app.id))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| anyhow!("launching {}: {e}", app.name))?;
    Ok(())
}
