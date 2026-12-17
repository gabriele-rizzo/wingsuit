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
    /// Tried before the smart model on tasks that need screenshots (`None`
    /// or "off" = straight to the smart model).
    pub vision_model: Option<String>,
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
    /// Speech language (BCP 47 or bare language, e.g. "it-IT", "it"). `None`:
    /// Parakeet detects it (Windows); macOS uses the system language.
    pub language: Option<String>,
    /// More languages to listen in at once (macOS: one recognizer each, the
    /// best transcript wins), e.g. ["en-US", "it-IT"]. Parakeet (Windows)
    /// detects the language itself and ignores this.
    pub languages: Vec<String>,
    /// Which text fields' contents the model sees.
    pub field_text: FieldTextMode,
}

impl AgentConfig {
    /// The languages speech recognition listens in, for
    /// [`crate::audio::pipeline`]: `language` first (the main one; it may
    /// itself be a comma list), then `languages`. `None`: the system
    /// language (macOS) or automatic (Parakeet).
    pub fn speech_languages(&self) -> Option<String> {
        let mut all: Vec<String> = Vec::new();
        for l in self.language.iter().flat_map(|l| l.split(',')).chain(self.languages.iter().map(String::as_str)) {
            let l = l.trim();
            if !l.is_empty() && !all.iter().any(|a| a.eq_ignore_ascii_case(l)) {
                all.push(l.to_string());
            }
        }
        (!all.is_empty()).then(|| all.join(","))
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: None,
            effort: "low".into(),
            smart_model: "sonnet".into(),
            // "medium" sometimes thought for 45 s (6k tokens) before acting.
            smart_effort: "low".into(),
            vision_model: Some("haiku".into()),
            max_steps: 6,
            max_smart_steps: 25,
            dry_run: false,
            no_overlay: false,
            no_reflex: false,
            yes: false,
            pace: 0,
            memory: true,
            language: None,
            languages: Vec::new(),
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

#[cfg(test)]
mod tests {
    use super::AgentConfig;

    #[test]
    fn speech_languages_combine_both_settings() {
        let mut a = AgentConfig::default();
        assert_eq!(a.speech_languages(), None);
        a.languages = vec!["en-US".into(), "it-IT".into()];
        assert_eq!(a.speech_languages().as_deref(), Some("en-US,it-IT"));
        a.language = Some("it-IT, de".into());
        assert_eq!(a.speech_languages().as_deref(), Some("it-IT,de,en-US"));
        // An old settings.json without the field still loads.
        let old: AgentConfig = serde_json::from_str(r#"{"language": null}"#).unwrap();
        assert!(old.languages.is_empty());
    }
}
