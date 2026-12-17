//! The user's stop button: pressing Esc, or moving the mouse yourself while
//! the agent cursor is showing, requests a stop (the running command is
//! abandoned and the model's turn interrupted). The agent's own input
//! (clicks, drags, `key escape`) doesn't count. Same as on Windows.

use std::sync::atomic::{AtomicBool, Ordering};

pub use wingsuit_core::stop::{agent_input, agent_moving, answering, request, requested, reset, set_answering};

static WATCHING: AtomicBool = AtomicBool::new(false);

/// Start the background watcher (once): Esc requests a stop.
pub fn watch_keys() {
    if WATCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("wingsuit-stop".into()).spawn(|| {
        let mut was_down = false;
        let mut last_mouse = crate::input::mouse_location();
        loop {
            let down = crate::input::key_held(0x35);
            // The agent's own Esc isn't the user's (see the Windows watcher).
            if !agent_moving() {
                if down && !was_down {
                    request();
                }
                was_down = down;
            }
            // The user grabbed the mouse while the agent is acting: hand back
            // control. Not while a question waits: they may be looking around.
            let mouse = crate::input::mouse_location();
            if let (Some(a), Some(b)) = (last_mouse, mouse) {
                let moved = (a.0 - b.0).abs() + (a.1 - b.1).abs() > 3.0;
                if moved && !agent_moving() && !answering() && crate::overlay::showing() {
                    request();
                }
            }
            last_mouse = mouse;
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    });
}