//! The desktop backend for this OS, under one set of names, so the engine
//! is written once: `Backend`, `Window`, `WindowSnapshot`, and the
//! `apps`, `events`, `overlay`, `stop` and `vision` modules.

#[cfg(target_os = "macos")]
pub use wingsuit_macos::{Backend, Window, WindowSnapshot, apps, events, glow, keys_down, overlay, stop, vision};
#[cfg(windows)]
pub use wingsuit_windows::{Backend, WindowSnapshot, apps, events, glow, keys_down, overlay, stop, vision};

/// A top-level window.
#[cfg(windows)]
pub type Window = uiautomation::UIElement;
