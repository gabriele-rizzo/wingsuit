//! The user's stop button.
//!
//! Pressing Esc, or moving the mouse yourself while the agent works, requests a
//! stop: the running command is abandoned and the model's turn interrupted.
//! The agent's own input (clicks, drags, `key escape`) doesn't count.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static STOP: AtomicBool = AtomicBool::new(false);
/// Until when (ms since epoch) mouse movement is the agent's own.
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

/// Mark the next `ms` milliseconds of input (mouse, Esc) as the agent's own.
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
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
        // The first read reports an Esc pressed any time before (even by
        // another process): the eval's setup stopped itself on an Esc from
        // minutes earlier. Read once to clear it; a key held now still counts.
        let mut was_down = unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) } as u16 & 0x8000 != 0;
        loop {
            // High bit: held now. Low bit: pressed since the last call, so a quick
            // tap between two polls isn't missed.
            let state = unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) } as u16;
            let down = state & 0x8000 != 0;
            // The agent's own Esc (closing a menu, eval setup) isn't the user's:
            // skip it, and leave was_down so an Esc the user is holding still
            // counts once the agent's input is over.
            if agent_moving() {
                std::thread::sleep(std::time::Duration::from_millis(15));
                continue;
            }
            if (down && !was_down) || state & 1 != 0 {
                request();
            }
            was_down = down;
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    });
}
