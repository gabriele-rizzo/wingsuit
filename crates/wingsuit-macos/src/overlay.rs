//! The agent cursor. Not drawn on macOS yet: the overlay accepts the same
//! calls as on Windows and does nothing.

pub struct Overlay;

impl Overlay {
    pub fn start() -> anyhow::Result<Self> {
        Ok(Overlay)
    }

    pub fn look_at(&self, _x: i32, _y: i32) {}

    pub fn idle(&self) {}
}

/// Nothing to restore: the system cursor is never hidden on macOS.
pub fn restore_system_cursor() {}
