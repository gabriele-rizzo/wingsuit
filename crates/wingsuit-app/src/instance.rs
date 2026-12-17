//! One Wingsuit at a time. Two would mean two tray icons, two microphone
//! listeners and two agents acting on the same "Hey Wingsuit". A second
//! launch (Start menu, double-click) asks the running one to open its window,
//! then exits.

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent, WaitForSingleObject};
use windows::core::w;

/// Held by the running instance: the lock, and the event a second launch sets.
pub struct Instance {
    _lock: HANDLE,
    open_requested: HANDLE,
}

// The handles are process-wide kernel objects, usable from any thread.
unsafe impl Send for Instance {}
unsafe impl Sync for Instance {}

/// `Some` for the first instance; `None` if one is already running (it has
/// been asked to show its window).
pub fn claim() -> Option<Instance> {
    unsafe {
        let lock = CreateMutexW(None, true, w!("Local\\WingsuitApp")).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\WingsuitOpenWindow")) {
                let _ = SetEvent(ev);
                let _ = CloseHandle(ev);
            }
            let _ = CloseHandle(lock);
            return None;
        }
        // Auto-reset: one wake-up per request.
        let open_requested = CreateEventW(None, false, false, w!("Local\\WingsuitOpenWindow")).ok()?;
        Some(Instance { _lock: lock, open_requested })
    }
}

impl Instance {
    /// Whether another launch asked for the window since the last call.
    pub fn open_requested(&self) -> bool {
        unsafe { WaitForSingleObject(self.open_requested, 0) == WAIT_OBJECT_0 }
    }
}