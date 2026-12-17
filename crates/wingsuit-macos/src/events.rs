//! Live UI change events. Not available on macOS yet: `Watcher::start`
//! fails and callers fall back to fresh snapshots.

use std::sync::mpsc::Receiver;
use std::time::Instant;

pub struct UiEvent {
    pub at: Instant,
    pub text: String,
}

pub struct Watcher {
    pub rx: Receiver<UiEvent>,
}

impl Watcher {
    pub fn start(_window: &crate::Window) -> anyhow::Result<Self> {
        anyhow::bail!("live UI events aren't available on macOS yet")
    }

    pub fn watches(&self, _window: &crate::Window) -> bool {
        false
    }

    pub fn pause(&self) {}

    pub fn is_active(&self) -> bool {
        true
    }

    pub fn resume(&self) -> usize {
        self.rx.try_iter().count()
    }
}