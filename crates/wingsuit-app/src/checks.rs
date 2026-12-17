//! Onboarding checks and helpers: the Claude Agent sign-in, microphone,
//! speech model (Windows) or on-device recognizer (macOS).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::platform;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claude {
    Checking,
    Missing,
    SignedOut { version: String },
    SignedIn { version: String, method: String },
}

/// Is Anthropic's official `claude` installed and signed in? (Only reads the
/// sign-in state; Wingsuit never touches credentials.)
pub fn check_claude() -> Claude {
    let run = |args: &[&str]| platform::claude_command().args(args).output().ok();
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

pub use platform::open_claude_login;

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
#[cfg(not(target_os = "macos"))]
#[derive(Debug, Clone, Default)]
pub struct Download {
    pub done: u64,
    pub total: u64,
    pub finished: bool,
    pub error: Option<String>,
}

#[cfg(not(target_os = "macos"))]
pub fn models_installed() -> bool {
    wingsuit_voice::models::paths().installed()
}

#[cfg(not(target_os = "macos"))]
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

/// macOS: whether on-device speech recognition works for the system language.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeechCheck {
    NotRun,
    Checking,
    /// Ready, in this language ("en-US").
    Ready(String),
    Failed(String),
}

/// Load the recognizer and run a moment of silence through it, in the background.
#[cfg(target_os = "macos")]
pub fn start_speech_check(slot: Arc<Mutex<SpeechCheck>>) {
    *slot.lock().unwrap() = SpeechCheck::Checking;
    std::thread::spawn(move || {
        let r = match platform::permissions::check_speech() {
            Ok(lang) => SpeechCheck::Ready(lang),
            Err(e) => SpeechCheck::Failed(format!("{e:#}")),
        };
        *slot.lock().unwrap() = r;
    });
}

pub use platform::record_shortcut;
pub use wingsuit_agent::keys::{key_name, shortcut_label};
