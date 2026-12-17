//! The privacy permissions Wingsuit needs on macOS, for the app's onboarding:
//! whether each is granted, asking for it, and opening its System Settings
//! pane. Only reads status and shows Apple's own prompts.

use objc2::runtime::{AnyClass, Bool};
use objc2::{msg_send, rc::Retained};
use objc2_foundation::NSString;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    /// Reading other apps' controls, clicking and typing.
    Accessibility,
    /// Screenshots for the vision brain.
    ScreenRecording,
    /// Seeing the push-to-talk keys and Esc while another app is in front.
    InputMonitoring,
    Microphone,
    SpeechRecognition,
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
}

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {}

/// AVMediaTypeAudio.
const AUDIO: &str = "soun";

/// AVAuthorizationStatus of the microphone: 0 not asked, 1 restricted, 2 denied, 3 allowed.
fn mic_status() -> isize {
    let Some(cls) = AnyClass::get(c"AVCaptureDevice") else { return 0 };
    let media = NSString::from_str(AUDIO);
    unsafe { msg_send![cls, authorizationStatusForMediaType: &*media] }
}

/// Whether `p` is granted.
pub fn granted(p: Permission) -> bool {
    match p {
        Permission::Accessibility => crate::ax::trusted(false),
        Permission::ScreenRecording => unsafe { CGPreflightScreenCaptureAccess() },
        Permission::InputMonitoring => unsafe { CGPreflightListenEventAccess() },
        Permission::Microphone => mic_status() == 3,
        Permission::SpeechRecognition => crate::speech::authorized(),
    }
}

/// Whether macOS will still show its prompt for `p` (never answered). Only
/// known for the microphone and speech recognition; the others are
/// reported as already asked once denied.
pub fn undecided(p: Permission) -> bool {
    match p {
        Permission::Microphone => mic_status() == 0,
        Permission::SpeechRecognition => crate::speech::undecided(),
        _ => false,
    }
}

/// Show macOS's prompt for `p` (returns at once; poll [`granted`]). A
/// permission that was already denied gets no prompt: open its pane instead.
pub fn request(p: Permission) {
    match p {
        Permission::Accessibility => {
            crate::ax::trusted(true);
        }
        Permission::ScreenRecording => {
            unsafe { CGRequestScreenCaptureAccess() };
        }
        Permission::InputMonitoring => {
            unsafe { CGRequestListenEventAccess() };
        }
        Permission::Microphone => {
            let Some(cls) = AnyClass::get(c"AVCaptureDevice") else { return };
            let media: Retained<NSString> = NSString::from_str(AUDIO);
            let done = block2::RcBlock::new(|_ok: Bool| {});
            let _: () = unsafe { msg_send![cls, requestAccessForMediaType: &*media, completionHandler: &*done] };
        }
        Permission::SpeechRecognition => {
            // Blocks until answered: off the caller's thread.
            std::thread::spawn(|| {
                let _ = crate::speech::authorize();
            });
        }
    }
}

/// The System Settings pane for `p`.
pub fn settings_url(p: Permission) -> &'static str {
    match p {
        Permission::Accessibility => "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
        Permission::ScreenRecording => "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
        Permission::InputMonitoring => "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent",
        Permission::Microphone => "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
        Permission::SpeechRecognition => "x-apple.systempreferences:com.apple.preference.security?Privacy_SpeechRecognition",
    }
}

/// Open the System Settings pane for `p`.
pub fn open_settings(p: Permission) {
    let _ = std::process::Command::new("open").arg(settings_url(p)).spawn();
}

/// Open Keyboard settings, where Dictation (and with it the on-device
/// speech model for a language) is turned on.
pub fn open_dictation_settings() {
    let _ = std::process::Command::new("open").arg("x-apple.systempreferences:com.apple.Keyboard-Settings.extension").spawn();
}

/// Whether on-device speech recognition works for the system language right
/// now (loads the model; takes a moment). The error says what to turn on.
pub fn check_speech() -> anyhow::Result<String> {
    let r = crate::speech::Recognizer::new(None, &[])?;
    r.check()?;
    Ok(r.language())
}

/// Whether the system appearance (and with it the menu bar) is dark.
pub fn dark_mode() -> bool {
    let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
    defaults.stringForKey(&NSString::from_str("AppleInterfaceStyle")).is_some_and(|s| s.to_string().eq_ignore_ascii_case("dark"))
}
