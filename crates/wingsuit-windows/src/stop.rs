//! The user's stop button.
//!
//! Pressing Esc, or moving the mouse yourself while the agent works, requests a
//! stop: the running command is abandoned and the model's turn interrupted.
//! The agent's own input (clicks, drags, `key escape`) doesn't count.

use std::sync::atomic::{AtomicBool, Ordering};

pub use wingsuit_core::stop::{agent_input, agent_moving, answering, request, requested, reset, set_answering};

static WATCHING: AtomicBool = AtomicBool::new(false);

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
