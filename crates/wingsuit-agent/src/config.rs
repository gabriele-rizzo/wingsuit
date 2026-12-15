//! Engine settings, independent of how they were chosen (CLI flags or the
//! app's settings screen).

use serde::{Deserialize, Serialize};

/// Which window to act on.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Target {
    /// Top-level window whose title contains this text; `None` = foreground.
    pub window: Option<String>,
    /// Seconds to wait before using the foreground window.
    #[serde(default)]
    pub delay: u64,
}

/// Which text fields' contents the model is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldTextMode {
    /// The focused field; every field when the instruction is about text
    /// ("replace…", "proofread…"); the model can `read` more.
    #[default]
    Auto,
    /// The focused field; the model can `read` more.
    Focused,
    /// Every field, always.
    All,
}

/// How the agent works.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Fast brain model (`None` = haiku).
    pub model: Option<String>,
    pub effort: String,
    pub smart_model: String,
    pub smart_effort: String,
    pub max_steps: usize,
    pub max_smart_steps: usize,
    pub dry_run: bool,
    pub no_overlay: bool,
    pub no_reflex: bool,
    /// Skip confirmation before risky clicks.
    pub yes: bool,
    pub pace: u64,
    /// Remember tips and recipes per app (%APPDATA%\wingsuit\memory).
    pub memory: bool,
    /// Decision model (Laya) between app memory and the brains; `None` = off.
    pub route: Option<crate::route::RouteConfig>,
    /// Append finished LLM-run commands to %APPDATA%\wingsuit\route-log.jsonl
    /// (instruction, control names, steps) to retrain the decision model.
    pub route_log: bool,
    /// Speech language (BCP 47 or bare language, e.g. "it-IT", "it"). `None`:
    /// Parakeet detects it (Windows); macOS uses the system language.
    pub language: Option<String>,
    /// Which text fields' contents the model sees.
    pub field_text: FieldTextMode,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: None,
            effort: "low".into(),
            smart_model: "sonnet".into(),
            // "medium" sometimes thought for 45 s (6k tokens) before acting.
            smart_effort: "low".into(),
            max_steps: 6,
            max_smart_steps: 25,
            dry_run: false,
            no_overlay: false,
            no_reflex: false,
            yes: false,
            pace: 0,
            memory: true,
            route: None,
            route_log: false,
            language: None,
            field_text: FieldTextMode::Auto,
        }
    }
}

/// How the user starts talking to Wingsuit.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Activation {
    /// Push-to-talk: all of these Windows virtual-key codes held (default
    /// Right Ctrl, Right Option on macOS). See [`crate::keys`].
    pub ptt_keys: Vec<u16>,
    /// Listen for "Hey Wingsuit" (on-device).
    pub wake_word: bool,
    /// Prime the session with the screen while the user talks.
    pub prime: bool,
}

/// Windows virtual-key code for Right Ctrl.
pub const VK_RCONTROL: u16 = 0xA3;
/// Windows virtual-key code for Right Alt (Right Option on a Mac keyboard,
/// which has no Right Ctrl).
pub const VK_RMENU: u16 = 0xA5;

/// The default push-to-talk key: Right Ctrl, or Right Option on macOS.
pub const DEFAULT_PTT: u16 = if cfg!(target_os = "macos") { VK_RMENU } else { VK_RCONTROL };

impl Default for Activation {
    fn default() -> Self {
        Self { ptt_keys: vec![DEFAULT_PTT], wake_word: false, prime: true }
    }
}
