//! The user's stop button: pressing Esc while the agent works requests a
//! stop (the running command is abandoned and the model's turn interrupted).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static STOP: AtomicBool = AtomicBool::new(false);
static AGENT_INPUT_UNTIL: AtomicU64 = AtomicU64::new(0);
static WATCHING: AtomicBool = AtomicBool::new(false);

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

/// Mark the next `ms` milliseconds of input as the agent's own.
pub fn agent_input(ms: u64) {
    AGENT_INPUT_UNTIL.store(now_ms() + ms, Ordering::SeqCst);
}

pub fn agent_moving() -> bool {
    now_ms() < AGENT_INPUT_UNTIL.load(Ordering::SeqCst)
}

/// Start the background watcher (once): Esc requests a stop.
pub fn watch_keys() {
    if WATCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("wingsuit-stop".into()).spawn(|| {
        let mut was_down = false;
        loop {
            let down = crate::input::key_held(0x35);
            if down && !was_down {
                request();
            }
            was_down = down;
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    });
}