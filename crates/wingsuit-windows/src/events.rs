//! Live screen changes as text events: the agent's "video feed".
//!
//! Instead of streaming pixels, Wingsuit subscribes to UI Automation events
//! (focus moves, names/values change, elements appear or disappear, windows and
//! menus open) and turns each into one short line such as
//! `focus -> Edit "Search"` or `changed Text "Display is 56"`. That is a
//! fraction of the tokens of a video stream and names elements exactly.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use uiautomation::events::{
    UIEventHandler, UIEventType, UIFocusChangedEventHandler, UIPropertyChangedEventHandler, UIStructureChangeEventHandler,
};
use uiautomation::types::{StructureChangeType, TreeScope, UIProperty};
use uiautomation::variants::Variant;
use uiautomation::{UIAutomation, UIElement};

#[derive(Debug, Clone)]
pub struct UiEvent {
    pub at: Instant,
    pub text: String,
}

/// Subscribes to a window's UI Automation events until dropped.
///
/// Subscribing costs ~150 ms, so the engine keeps one per window across
/// commands: [`Watcher::pause`] between commands (handlers return at once,
/// nothing queues up), [`Watcher::resume`] at the next one.
pub struct Watcher {
    automation: UIAutomation,
    pub rx: Receiver<UiEvent>,
    /// The watched window (native handle) and its process.
    hwnd: isize,
    pid: u32,
    /// Off while paused: handlers drop events without reading the element.
    active: Arc<AtomicBool>,
}

fn label(el: &UIElement) -> String {
    let role = el.get_control_type().map(|t| format!("{t:?}")).unwrap_or_else(|_| "Element".into());
    let name: String = el.get_name().unwrap_or_default().trim().chars().take(70).collect();
    if el.is_password().unwrap_or(false) {
        return format!("{role} (secret)");
    }
    if name.is_empty() { role } else { format!("{role} \"{name}\"") }
}

impl Watcher {
    pub fn start(window: &UIElement) -> Result<Self> {
        let automation = crate::new_automation()?;
        let (tx, rx) = channel::<UiEvent>();
        let pid = window.get_process_id().unwrap_or(0);
        let hwnd = window.get_native_window_handle().ok().map(isize::from).unwrap_or(0);
        let active = Arc::new(AtomicBool::new(true));
        // Apps often raise the same event several times in a row; forward a line
        // only if it differs from the previous one or 150 ms have passed.
        let last: Arc<Mutex<(String, Instant)>> = Arc::new(Mutex::new((String::new(), Instant::now())));
        let send = move |tx: &Sender<UiEvent>, text: String| {
            let now = Instant::now();
            let mut l = last.lock().unwrap();
            if l.0 == text && now.duration_since(l.1) < Duration::from_millis(150) {
                return;
            }
            *l = (text.clone(), now);
            let _ = tx.send(UiEvent { at: now, text });
        };

        // Focus is global; keep only the target app's.
        let t = tx.clone();
        let send_focus = send.clone();
        let on = active.clone();
        let focus: Box<uiautomation::events::CustomFocusChangedEventHandlerFn> = Box::new(move |el| {
            if on.load(Ordering::Relaxed) && el.get_process_id().unwrap_or(0) == pid {
                send_focus(&t, format!("focus -> {}", label(el)));
            }
            Ok(())
        });
        automation.add_focus_changed_event_handler(None, &UIFocusChangedEventHandler::from(focus))?;

        // Names, values and states changing anywhere in the window.
        let t = tx.clone();
        let send_props = send.clone();
        let on = active.clone();
        let props: Box<uiautomation::events::CustomPropertyChangedEventHandlerFn> =
            Box::new(move |el, prop: UIProperty, value: Variant| {
                if !on.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let what = match prop {
                    UIProperty::Name => "changed".to_string(),
                    UIProperty::ValueValue if el.is_password().unwrap_or(false) => "value changed".to_string(),
                    UIProperty::ValueValue => format!("value = {}", value.to_string().chars().take(80).collect::<String>()),
                    UIProperty::ToggleToggleState => format!("toggle = {value}"),
                    UIProperty::SelectionItemIsSelected => format!("selected = {value}"),
                    UIProperty::ExpandCollapseExpandCollapseState => format!("expanded state = {value}"),
                    UIProperty::IsEnabled => format!("enabled = {value}"),
                    other => format!("{other:?} = {value}"),
                };
                send_props(&t, format!("{what} {}", label(el)));
                Ok(())
            });
        automation.add_property_changed_event_handler(
            window,
            TreeScope::Subtree,
            None,
            &UIPropertyChangedEventHandler::from(props),
            &[
                UIProperty::Name,
                UIProperty::ValueValue,
                UIProperty::ToggleToggleState,
                UIProperty::SelectionItemIsSelected,
                UIProperty::ExpandCollapseExpandCollapseState,
                UIProperty::IsEnabled,
            ],
        )?;

        // Elements appearing / disappearing.
        let t = tx.clone();
        let send_structure = send.clone();
        let on = active.clone();
        let structure: Box<uiautomation::events::CustomStructureChangedEventHandlerFn> =
            Box::new(move |el, kind: StructureChangeType, _| {
                if !on.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let what = match kind {
                    StructureChangeType::ChildAdded | StructureChangeType::ChildrenBulkAdded => "appeared in",
                    StructureChangeType::ChildRemoved | StructureChangeType::ChildrenBulkRemoved => "removed from",
                    StructureChangeType::ChildrenInvalidated | StructureChangeType::ChildrenReordered => "rearranged",
                };
                // Unnamed static pieces (layout fragments) are noise.
                let l = label(el);
                if !l.contains('"') {
                    return Ok(());
                }
                send_structure(&t, format!("{what} {l}"));
                Ok(())
            });
        automation.add_structure_changed_event_handler(
            window,
            TreeScope::Subtree,
            None,
            &UIStructureChangeEventHandler::from(structure),
        )?;

        // Menus, tooltips, dialogs and other windows of the same app.
        let root = automation.get_root_element()?;
        for (event, scope_el, scope) in [
            (UIEventType::MenuOpened, window.clone(), TreeScope::Subtree),
            // Top-level windows are the desktop's children: a Subtree handler on
            // the desktop makes UI Automation hook every element of every app
            // (seen: 20 s to register, the command waiting on it).
            (UIEventType::Window_WindowOpened, root.clone(), TreeScope::Children),
            // ...and an app's dialogs often sit inside its own window.
            (UIEventType::Window_WindowOpened, window.clone(), TreeScope::Subtree),
            (UIEventType::Window_WindowClosed, root.clone(), TreeScope::Children),
            (UIEventType::Notification, window.clone(), TreeScope::Subtree),
        ] {
            let t = tx.clone();
            let send_h = send.clone();
            let on = active.clone();
            let h: Box<uiautomation::events::CustomEventHandlerFn> = Box::new(move |el, ev| {
                if !on.load(Ordering::Relaxed) || el.get_process_id().unwrap_or(0) != pid {
                    return Ok(());
                }
                let what = match ev {
                    UIEventType::MenuOpened => "menu opened",
                    UIEventType::Window_WindowOpened => "window opened",
                    UIEventType::Window_WindowClosed => "window closed",
                    UIEventType::Notification => "notification from",
                    _ => "event on",
                };
                send_h(&t, format!("{what}: {}", label(el)));
                Ok(())
            });
            automation.add_automation_event_handler(event, &scope_el, scope, None, &UIEventHandler::from(h))?;
        }
        Ok(Self { automation, rx, hwnd, pid, active })
    }

    /// Whether this watcher is subscribed to `window` and that window is
    /// still open (a closed window's handle can be reused by another app).
    pub fn watches(&self, window: &UIElement) -> bool {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};
        if self.hwnd == 0 || window.get_native_window_handle().ok().map(isize::from) != Some(self.hwnd) {
            return false;
        }
        let h = HWND(self.hwnd as *mut _);
        let mut pid = 0u32;
        unsafe {
            if !IsWindow(Some(h)).as_bool() {
                return false;
            }
            GetWindowThreadProcessId(h, Some(&mut pid));
        }
        pid == self.pid
    }

    /// Stop forwarding events (between commands).
    pub fn pause(&self) {
        self.active.store(false, Ordering::Relaxed);
    }

    /// Whether events are being forwarded (not paused).
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Forward events again, after dropping any still queued. Returns how
    /// many were dropped.
    pub fn resume(&self) -> usize {
        self.active.store(true, Ordering::Relaxed);
        self.rx.try_iter().count()
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.automation.remove_all_event_handlers();
    }
}
