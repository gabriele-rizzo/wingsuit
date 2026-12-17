//! What differs between Windows and macOS, under one set of names, so the
//! app is written once: the desktop backend's glow, caption, stop and apps
//! modules, single-instance lock, opening files, recording a shortcut, the
//! tray / menu-bar colour, and the words for "tray" and "PC".

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;
