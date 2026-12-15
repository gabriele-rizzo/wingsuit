//! Onboarding checks and helpers: Claude Code, microphone, speech model,
//! and recording a push-to-talk shortcut.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claude {
    Checking,
    Missing,
    SignedOut { version: String },
    SignedIn { version: String, method: String },
}

/// Is the official Claude Code installed and signed in? (Only reads the
/// sign-in state; Wingsuit never touches credentials.)
pub fn check_claude() -> Claude {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW: no console flashing up from the desktop app.
    let run = |args: &[&str]| std::process::Command::new("claude").args(args).creation_flags(0x0800_0000).output().ok();
    let Some(v) = run(&["--version"]).filter(|o| o.status.success()) else { return Claude::Missing };
    let version = String::from_utf8_lossy(&v.stdout).trim().to_string();
    let status = run(&["auth", "status"]).map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    let json: serde_json::Value = serde_json::from_str(&status).unwrap_or_default();
    if json["loggedIn"].as_bool() == Some(true) {
        Claude::SignedIn { version, method: json["authMethod"].as_str().unwrap_or("claude.ai").to_string() }
    } else {
        Claude::SignedOut { version }
    }
}

/// Opens a terminal running `claude auth login` (the user signs in there).
pub fn open_claude_login() {
    let _ = std::process::Command::new("cmd").args(["/c", "start", "Sign in to Claude", "cmd", "/k", "claude auth login"]).spawn();
}

/// Live microphone level (0..1000 = -60..0 dB) and device name.
pub struct MicMeter {
    pub level: Arc<AtomicU32>,
    pub device: Arc<Mutex<String>>,
    _mic: Option<wingsuit_voice::mic::Mic>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl MicMeter {
    pub fn start() -> Self {
        let level = Arc::new(AtomicU32::new(0));
        let device = Arc::new(Mutex::new(String::from("(no microphone)")));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mic = wingsuit_voice::mic::start().ok();
        if let Some(m) = &mic {
            *device.lock().unwrap() = m.device.clone();
        }
        Self { level, device, _mic: mic, stop }
    }

    /// Pull pending audio and update the level; call from a timer.
    pub fn poll(&self) {
        let Some(m) = &self._mic else { return };
        let mut sum = 0.0f64;
        let mut n = 0usize;
        while let Ok(chunk) = m.rx.try_recv() {
            sum += chunk.iter().map(|s| (*s as f64) * (*s as f64)).sum::<f64>();
            n += chunk.len();
        }
        if n > 0 {
            let db = 20.0 * ((sum / n as f64).sqrt().max(1e-9)).log10();
            let v = (((db + 60.0) / 60.0).clamp(0.0, 1.0) * 1000.0) as u32;
            // fast attack, slow release
            let old = self.level.load(Ordering::Relaxed);
            self.level.store(if v > old { v } else { (old * 4 + v) / 5 }, Ordering::Relaxed);
        }
        let _ = &self.stop;
    }
}

/// Model download progress (bytes) shared with the UI.
#[derive(Debug, Clone, Default)]
pub struct Download {
    pub done: u64,
    pub total: u64,
    pub finished: bool,
    pub error: Option<String>,
}

pub fn models_installed() -> bool {
    wingsuit_voice::models::paths().installed()
}

pub fn start_download(progress: Arc<Mutex<Download>>) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build();
        let Ok(rt) = rt else { return };
        let p2 = progress.clone();
        let r = rt.block_on(wingsuit_voice::models::download(move |_label, done, total| {
            let mut d = p2.lock().unwrap();
            d.done = done;
            d.total = total;
        }));
        let mut d = progress.lock().unwrap();
        d.finished = true;
        d.error = r.err().map(|e| format!("{e:#}"));
    });
}

/// Record a shortcut: waits for keys to be pressed, returns the largest set
/// held at once after all are released (or after a timeout).
pub fn record_shortcut(timeout: Duration) -> Vec<u16> {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    let start = Instant::now();
    let mut best: Vec<u16> = Vec::new();
    let mut seen_any = false;
    // Ignore keys already held when recording starts (e.g. the mouse button).
    std::thread::sleep(Duration::from_millis(200));
    while start.elapsed() < timeout {
        let held: Vec<u16> = (0x08u16..=0xFE)
            .filter(|vk| !matches!(vk, 0x10..=0x12)) // generic Shift/Ctrl/Alt: keep left/right ones
            .filter(|vk| unsafe { GetAsyncKeyState(*vk as i32) as u16 & 0x8000 != 0 })
            .collect();
        if !held.is_empty() {
            seen_any = true;
            if held.len() >= best.len() {
                best = held;
            }
        } else if seen_any {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    best
}

/// Human name of a virtual-key code.
pub fn key_name(vk: u16) -> String {
    match vk {
        0xA0 => "Left Shift".into(),
        0xA1 => "Right Shift".into(),
        0xA2 => "Left Ctrl".into(),
        0xA3 => "Right Ctrl".into(),
        0xA4 => "Left Alt".into(),
        0xA5 => "Right Alt".into(),
        0x5B => "Left Win".into(),
        0x5C => "Right Win".into(),
        0x20 => "Space".into(),
        0x09 => "Tab".into(),
        0x14 => "Caps Lock".into(),
        0x1B => "Esc".into(),
        0x0D => "Enter".into(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => (vk as u8 as char).to_string(),
        0xC0 => "`".into(),
        0x05 => "Mouse 4".into(),
        0x06 => "Mouse 5".into(),
        other => format!("Key {other:#04x}"),
    }
}

pub fn shortcut_label(keys: &[u16]) -> String {
    if keys.is_empty() {
        return "(none)".into();
    }
    keys.iter().map(|k| key_name(*k)).collect::<Vec<_>>().join(" + ")
}
