//! The Wingsuit engine, shared by the `wingsuit` CLI and the desktop app.
//!
//! - [`engine`]: reflex layer -> fast brain -> smart brain (vision), the voice
//!   runtime (`live`) and typed instructions (`ask`).
//! - [`events`]: what the engine is doing, for the CLI to print and the app to show.
//! - [`config`]: settings (target window, models, activation).
//! - [`route`]: the decision model (Laya) between app memory and the brains.

pub mod config;
pub mod eval;
pub mod events;
pub mod memory;
pub mod prompt;
pub mod route;
pub mod wake;

#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod engine;
#[cfg(windows)]
pub mod helpers;

pub use config::{Activation, AgentConfig, Target};
pub use events::AgentEvent;
