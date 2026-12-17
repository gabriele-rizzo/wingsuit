//! The user's stop button: the shared flag. Pressing Esc, or moving the mouse
//! yourself while the agent works, requests a stop: the running command is
//! abandoned and the model's turn interrupted. The agent's own input (clicks,
//! drags, `key escape`) doesn't count. Each platform crate watches its own keys
//! and re-exports these. While Wingsuit waits for the user's answer, moving
//! the mouse doesn't stop it (the user may look around to answer); Esc does.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static STOP: AtomicBool = AtomicBool::new(false);
/// Until when (ms since epoch) mouse movement is the agent's own.
static AGENT_INPUT_UNTIL: AtomicU64 = AtomicU64::new(0);
/// Wingsuit is waiting for the user to answer a question or confirmation.
static ANSWERING: AtomicBool = AtomicBool::new(false);

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Ask the running command to stop.
pub fn request() {
    STOP.store(true, Ordering::SeqCst);
}

/// Whether a stop was requested (doesn't clear it).
pub fn requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Clear the flag before starting a new command.
pub fn reset() {
    STOP.store(false, Ordering::SeqCst);
}

/// Mark the next `ms` milliseconds of input (mouse, Esc) as the agent's own.
pub fn agent_input(ms: u64) {
    AGENT_INPUT_UNTIL.store(now_ms() + ms, Ordering::SeqCst);
}

pub fn agent_moving() -> bool {
    now_ms() < AGENT_INPUT_UNTIL.load(Ordering::SeqCst)
}

/// Waiting for the user's answer (or not any more). Nothing the agent does
/// is under way meanwhile, so the next Esc is the user's: the agent-input
/// grace period ends now instead of swallowing it.
pub fn set_answering(on: bool) {
    ANSWERING.store(on, Ordering::SeqCst);
    if on {
        AGENT_INPUT_UNTIL.store(0, Ordering::SeqCst);
    }
}

/// Whether Wingsuit waits for the user's answer: mouse movement isn't a stop.
pub fn answering() -> bool {
    ANSWERING.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_for_an_answer_lets_the_next_esc_through() {
        agent_input(10_000);
        assert!(agent_moving());
        set_answering(true);
        assert!(answering());
        assert!(!agent_moving());
        set_answering(false);
        assert!(!answering());
    }
}
