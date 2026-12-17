//! Windows backend: reads a window's UI Automation tree in one cached call and
//! executes [`wingsuit_core::Action`]s against it.

#![cfg(windows)]

pub mod apps;
pub mod caption;
mod clipboard;
pub mod events;
pub mod glow;
pub mod overlay;
pub mod stop;
pub mod vision;

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use uiautomation::inputs::{Keyboard, Mouse};
use uiautomation::patterns::{
    UIExpandCollapsePattern, UIInvokePattern, UIPatternType, UISelectionItemPattern, UITextPattern, UITogglePattern, UIValuePattern,
    UIWindowPattern,
};
use uiautomation::types::{Handle, Point, TreeScope, UIProperty, WindowVisualState};
use uiautomation::{UIAutomation, UIElement};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use wingsuit_core::{Action, Rect, Snapshot, UiNode};

/// What happened when an action ran (shared by every platform backend).
pub use wingsuit_core::Outcome;

pub struct Backend {
    automation: UIAutomation,
    /// Stable element ids: UI Automation runtime id -> small number. An element
    /// keeps its id across snapshots, so the model can reuse ids and the live
    /// session can be sent only what changed.
    ids: std::cell::RefCell<std::collections::HashMap<String, usize>>,
    /// Chromium pages (window id, title) that never exposed content (e.g. a
    /// canvas): don't wait for them again on every snapshot.
    no_web_content: std::cell::RefCell<std::collections::HashSet<(usize, String)>>,
}

/// A snapshot plus the live elements its ids point to.
pub struct WindowSnapshot {
    pub snapshot: Snapshot,
    window: UIElement,
    elements: std::collections::HashMap<usize, UIElement>,
}

impl Backend {
    pub fn new() -> Result<Self> {
        // Physical pixels everywhere: UIA rectangles, mouse input and the overlay agree.
        unsafe {
            let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
        }
        Ok(Self { automation: new_automation().context("initialising UI Automation")?, ids: Default::default(), no_web_content: Default::default() })
    }

    /// Top-level window whose title contains `needle` (case-insensitive).
    pub fn find_window(&self, needle: &str) -> Result<UIElement> {
        let needle = needle.to_lowercase();
        for (hwnd, title) in desktop_windows(true) {
            if title.to_lowercase().contains(&needle)
                && let Ok(el) = self.automation.element_from_handle(Handle::from(hwnd))
            {
                return Ok(el);
            }
        }
        bail!("no top-level window title contains \"{needle}\"")
    }

    /// Visible, named top-level windows with their titles, front to back
    /// (not minimized, not Wingsuit's own).
    pub fn top_level_windows(&self) -> Result<Vec<(String, UIElement)>> {
        Ok(desktop_windows(false)
            .into_iter()
            .filter_map(|(hwnd, title)| self.automation.element_from_handle(Handle::from(hwnd)).ok().map(|el| (title, el)))
            .collect())
    }

    /// The window to act on: the foreground one, unless that's Wingsuit's own
    /// window (the user just opened it), then the next one in z-order.
    pub fn target_window(&self) -> Result<UIElement> {
        let me = std::process::id();
        let fg = self.foreground_window()?;
        if fg.get_process_id().unwrap_or(0) != me {
            return Ok(fg);
        }
        self.top_level_windows()?
            .into_iter()
            .map(|(_, el)| el)
            .find(|el| el.get_process_id().unwrap_or(me) != me && !matches!(el.get_classname().unwrap_or_default().as_str(), "Shell_TrayWnd" | "Progman"))
            .ok_or_else(|| anyhow!("no other window to act on"))
    }

    /// Executable name of the window's process, lowercase without ".exe"
    /// ("chrome", "calculatorapp").
    pub fn process_name(&self, window: &UIElement) -> String {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
        let Ok(pid) = window.get_process_id() else { return String::new() };
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
            let mut buf = [0u16; 520];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
            let _ = CloseHandle(h);
            if !ok {
                return String::new();
            }
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            std::path::Path::new(&path).file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default()
        }
    }

    /// The app a snapshot's window belongs to (as [`Backend::process_name`]).
    pub fn app_name(&self, snap: &WindowSnapshot) -> String {
        self.process_name(&snap.window)
    }

    /// Names of the selected rows in the window's lists, trees and grids (the
    /// processes picked in Task Manager). Read on demand: only for an action
    /// that would end them.
    pub fn selected_items(&self, snap: &WindowSnapshot) -> Vec<String> {
        fn walk(n: &wingsuit_core::UiNode, snap: &WindowSnapshot, out: &mut Vec<String>) {
            if let Some(el) = snap.elements.get(&n.id) {
                if matches!(n.role.as_str(), "List" | "Tree" | "DataGrid" | "Table") {
                    if let Ok(p) = el.get_pattern::<uiautomation::patterns::UISelectionPattern>() {
                        out.extend(p.get_selection().unwrap_or_default().iter().filter_map(|e| e.get_name().ok()));
                    }
                } else if matches!(n.role.as_str(), "ListItem" | "TreeItem" | "DataItem")
                    && el.get_pattern::<UISelectionItemPattern>().and_then(|p| p.is_selected()).unwrap_or(false)
                {
                    out.push(n.name.clone());
                }
            }
            n.children.iter().for_each(|c| walk(c, snap, out));
        }
        let mut out = Vec::new();
        walk(&snap.snapshot.root, snap, &mut out);
        out
    }

    /// The text value of an element in a snapshot (e.g. a browser's address bar).
    pub fn element_value(&self, snap: &WindowSnapshot, id: usize) -> Option<String> {
        let el = snap.elements.get(&id)?;
        let p: UIValuePattern = el.get_pattern().ok()?;
        p.get_value().ok()
    }

    /// Titles of the open app windows (for the model's context), front to
    /// back. Win32 only, no UI Automation call per window: ~1 ms, where
    /// [`Backend::top_level_windows`] can take hundreds when an app is slow.
    pub fn window_titles(&self) -> Vec<String> {
        use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
        desktop_windows(false)
            .into_iter()
            .filter(|(hwnd, _)| {
                let mut buf = [0u16; 64];
                let n = unsafe { GetClassNameW(*hwnd, &mut buf) };
                !matches!(String::from_utf16_lossy(&buf[..n.max(0) as usize]).as_str(), "Shell_TrayWnd" | "Progman")
            })
            .map(|(_, t)| t)
            .collect()
    }

    /// The same number for the same window across reads (to tell which
    /// windows are new since some earlier moment): its HWND.
    pub fn window_key(&self, window: &UIElement) -> u64 {
        window.get_native_window_handle().map(|h| isize::from(h) as u64).unwrap_or(0)
    }

    /// Close a window: the eval's cleanup of the test documents it made.
    /// An app that asks about unsaved changes is left asking (its dialog
    /// names its buttons in the system language); Notepad keeps unsaved
    /// tabs in its session without asking.
    pub fn close_window(&self, window: &UIElement) -> Result<()> {
        let p: UIWindowPattern = window.get_pattern().context("the window can't be closed")?;
        p.close().context("closing the window")?;
        Ok(())
    }

    /// Answer a prompt that closing a tab or window put up. Its buttons are
    /// named in the system language, so nothing is answered on Windows.
    pub fn confirm_close(&self, _window: &UIElement) -> bool {
        false
    }

    /// Whether the process started at or after `since` (so the caller launched it).
    pub fn started_since(&self, pid: u32, since: std::time::SystemTime) -> bool {
        use windows::Win32::Foundation::{CloseHandle, FILETIME};
        use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
            let (mut created, mut exited, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
            let ok = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user).is_ok();
            let _ = CloseHandle(h);
            if !ok {
                return false;
            }
            // 100 ns ticks since 1601.
            let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
            let Some(unix) = ticks.checked_sub(116_444_736_000_000_000) else { return false };
            std::time::UNIX_EPOCH + Duration::from_nanos(unix * 100) >= since
        }
    }

    /// Windows apps exit with their last window: nothing more to do (an app
    /// still running in the background is left alone, as on macOS one with
    /// windows open is).
    pub fn quit_app(&self, _pid: u32) -> Result<()> {
        Ok(())
    }

    /// Bring the open window best matching `query` to the front.
    pub fn switch_to(&self, query: &str) -> Result<UIElement> {
        let q = query.trim().trim_matches('"').to_lowercase();
        let wins = self.top_level_windows()?;
        let me = std::process::id();
        let found = wins
            .iter()
            .filter(|(_, el)| el.get_process_id().unwrap_or(me) != me)
            .find(|(t, _)| t.to_lowercase() == q)
            .or_else(|| wins.iter().filter(|(_, el)| el.get_process_id().unwrap_or(me) != me).find(|(t, _)| t.to_lowercase().contains(&q)))
            .map(|(_, el)| el.clone())
            .ok_or_else(|| anyhow!("no open window matches \"{query}\""))?;
        self.activate(&found)?;
        Ok(found)
    }

    /// Launch an app by name and return its window once it appears (up to ~10 s:
    /// Store apps like Calculator can take longer than 6 s from cold).
    pub fn open_app(&self, name: &str) -> Result<(String, UIElement)> {
        let app = apps::find(name).ok_or_else(|| anyhow!("no app called \"{name}\" in the Start menu"))?;
        let handle = |w: &UIElement| w.get_native_window_handle().ok().map(isize::from);
        let before = self.foreground_window().ok().and_then(|w| handle(&w));
        let existing: std::collections::HashSet<isize> = self.top_level_windows().unwrap_or_default().iter().filter_map(|(_, w)| handle(w)).collect();
        apps::launch(&app)?;
        let start = std::time::Instant::now();
        let mut polls = 0u32;
        while start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(150));
            polls += 1;
            if let Ok(fg) = self.foreground_window() {
                let h = handle(&fg);
                if h != before && fg.get_process_id().unwrap_or(0) != std::process::id() && !fg.get_name().unwrap_or_default().is_empty() {
                    // Give the window a moment to build its UI.
                    std::thread::sleep(Duration::from_millis(300));
                    return Ok((app.name, fg));
                }
            }
            // Windows may refuse the new window the foreground (a launcher
            // in the background can't hand it over): it opens behind. A new
            // window titled like the app is it; bring it forward ourselves.
            if polls.is_multiple_of(3)
                && let Some((_, w)) = self.top_level_windows().unwrap_or_default().into_iter().find(|(t, w)| {
                    handle(w).is_some_and(|h| !existing.contains(&h)) && title_matches_app(t, &app.name)
                })
            {
                let _ = self.activate(&w);
                std::thread::sleep(Duration::from_millis(300));
                return Ok((app.name, w));
            }
        }
        Err(anyhow!("{} started but no window appeared", app.name))
    }

    pub fn foreground_window(&self) -> Result<UIElement> {
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_invalid() {
            bail!("no foreground window");
        }
        Ok(self.automation.element_from_handle(Handle::from(hwnd))?)
    }

    /// Bring a window to the front, restoring it first if it is minimized
    /// (a minimized window's children are all off-screen, so the snapshot is empty).
    pub fn activate(&self, window: &UIElement) -> Result<()> {
        if let Ok(p) = window.get_pattern::<UIWindowPattern>()
            && p.get_window_visual_state().ok() == Some(WindowVisualState::Minimized)
        {
            p.set_window_visual_state(WindowVisualState::Normal).context("restoring minimized window")?;
            // Children report off-screen until the restore animation ends.
            std::thread::sleep(Duration::from_millis(300));
        }
        // Already in front: leave its focus where it is (see bring_forward).
        let fg = unsafe { GetForegroundWindow() };
        let mut fg_pid = 0u32;
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        }
        if !fg.is_invalid() && window.get_process_id().ok() == Some(fg_pid) && window.get_native_window_handle().ok().map(isize::from) == Some(fg.0 as isize) {
            return Ok(());
        }
        window.set_focus().context("focusing target window")?;
        Ok(())
    }

    /// Whether two elements belong to the same process (e.g. an app and its dialog).
    pub fn same_process(&self, a: &UIElement, b: &UIElement) -> bool {
        matches!((a.get_process_id(), b.get_process_id()), (Ok(x), Ok(y)) if x == y)
    }

    /// Snapshot the whole subtree of `window` with a single cross-process call.
    ///
    /// Chromium-based windows (Chrome, Edge, Electron apps) only build the web
    /// content's accessibility tree once an accessibility client shows up, and
    /// can switch it off again when idle. If the page area is still empty, give
    /// it a moment and read again.
    pub fn snapshot(&self, window: &UIElement) -> Result<WindowSnapshot> {
        let chromium = window.get_classname().is_ok_and(|c| c.starts_with("Chrome_WidgetWin"));
        let mut snap = self.snapshot_once(window, chromium)?;
        let page = (snap.snapshot.root.id, snap.snapshot.window_title.clone());
        if chromium && !has_web_content(&snap.snapshot.root) && !self.no_web_content.borrow().contains(&page) {
            // Measured: a big page (Wikipedia) in a Chrome that had no
            // accessibility client yet stayed empty for over 800 ms.
            let deadline = std::time::Instant::now() + Duration::from_millis(2000);
            while !has_web_content(&snap.snapshot.root) && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
                snap = self.snapshot_once(window, chromium)?;
            }
            if !has_web_content(&snap.snapshot.root) {
                self.no_web_content.borrow_mut().insert(page);
            }
        }
        Ok(snap)
    }

    fn snapshot_once(&self, window: &UIElement, chromium: bool) -> Result<WindowSnapshot> {
        let req = self.automation.create_cache_request()?;
        for p in [
            UIProperty::Name,
            UIProperty::ControlType,
            UIProperty::BoundingRectangle,
            UIProperty::IsEnabled,
            UIProperty::IsOffscreen,
            UIProperty::IsPassword,
            UIProperty::HasKeyboardFocus,
            UIProperty::RuntimeId,
            UIProperty::ValueValue,
        ] {
            req.add_property(p)?;
        }
        for p in [
            UIPatternType::Invoke,
            UIPatternType::Toggle,
            UIPatternType::SelectionItem,
            UIPatternType::ExpandCollapse,
            UIPatternType::Value,
            UIPatternType::Text,
        ] {
            req.add_pattern(p)?;
        }
        req.set_tree_scope(TreeScope::Subtree)?;
        // Skip off-screen elements on the provider's side: a long web page
        // keeps thousands of them (Wikipedia: 1275 kept, ~800 ms with them
        // fetched and dropped here). build_node still drops any that slip by.
        let on_screen = self.automation.create_property_condition(UIProperty::IsOffscreen, uiautomation::variants::Variant::from(false), None)?;
        req.set_tree_filter(self.automation.create_and_condition(self.automation.get_control_view_condition()?, on_screen)?)?;
        // Chrome sometimes answers mid-update with a malformed cache response:
        // once more after a moment.
        let root = match window.build_updated_cache(&req) {
            Ok(r) => r,
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(150));
                window.build_updated_cache(&req).context("caching window subtree")?
            }
        };

        let mut elements = std::collections::HashMap::new();
        let mut ids = self.ids.borrow_mut();
        let mut root_node = build_node(&root, &mut elements, &mut ids, "", 0, false).ok_or_else(|| anyhow!("window is not visible"))?;
        let window_title = root.get_cached_name().unwrap_or_default();
        if chromium {
            drop_background_pages(&mut root_node, &window_title);
        }
        let snapshot = Snapshot {
            window_title,
            root: root_node,
            node_count: elements.len(),
        };
        Ok(WindowSnapshot { snapshot, window: window.clone(), elements })
    }

    /// Run an action. `target` is the element id already resolved from the
    /// action's target (see [`wingsuit_core::Snapshot::resolve`]).
    pub fn execute(&self, snap: &WindowSnapshot, action: &Action, target: Option<usize>) -> Result<Outcome> {
        self.execute_with(snap, action, target, None)
    }

    /// Like [`Backend::execute`], with the screenshot pixel actions refer to.
    pub fn execute_with(&self, snap: &WindowSnapshot, action: &Action, target: Option<usize>, frame: Option<&vision::Frame>) -> Result<Outcome> {
        if stop::requested() {
            bail!("stopped by the user");
        }
        // Our own mouse movement must not look like the user taking over.
        stop::agent_input(match action {
            // A drag rests, presses and moves for up to ~1 s (wingsuit_core::pointer).
            Action::Drag(..) => 2000,
            _ => 400,
        });
        let r = self.execute_inner(snap, action, target, frame);
        stop::agent_input(150);
        r
    }

    fn execute_inner(&self, snap: &WindowSnapshot, action: &Action, target: Option<usize>, frame: Option<&vision::Frame>) -> Result<Outcome> {
        let at = |x: f32, y: f32| -> Result<Point> {
            let f = frame.ok_or_else(|| anyhow!("pixel actions need a screenshot: use look first"))?;
            let (sx, sy) = f.to_screen(x, y);
            Ok(Point::new(sx, sy))
        };
        let el = || {
            let id = target.ok_or_else(|| anyhow!("action has no resolved target"))?;
            snap.elements.get(&id).ok_or_else(|| anyhow!("element {id} is not in the snapshot"))
        };
        match action {
            Action::Click(_) => click(el()?)?,
            Action::DoubleClick(_) => mouse().double_click(&center(el()?)?)?,
            Action::RightClick(_) => mouse().right_click(&center(el()?)?)?,
            Action::Focus(_) => el()?.set_focus()?,
            Action::Type { text, .. } => {
                let e = el()?;
                e.set_focus()?;
                type_lines(text)?;
            }
            Action::Set { text, .. } => {
                let e = el()?;
                if e.get_control_type().is_ok_and(|t| t == uiautomation::types::ControlType::ComboBox) {
                    self.choose_option(e, text)?;
                } else {
                    let value: UIValuePattern = e.get_pattern().context("element has no Value pattern; use type")?;
                    value.set_value(text)?;
                }
            }
            Action::Key(keys) => {
                bring_forward(&snap.window);
                match vk_combo(keys) {
                    Some((mods, vk)) => send_vk_combo(&mods, vk)?,
                    None => Keyboard::default().send_keys(&key_expression(keys))?,
                }
            }
            Action::Wait(ms) => std::thread::sleep(Duration::from_millis(*ms)),
            Action::Say(_) | Action::Expect(_) | Action::Expand(_) | Action::Read(_) | Action::Look | Action::Zoom(..) | Action::Escalate | Action::Ask(_) | Action::OpenApp(_) | Action::SwitchTo(_) | Action::Learn(_) | Action::Done(_) => {
                return Outcome::of_meta(action, target).unwrap_or(Ok(Outcome::Ok)).map_err(|e| anyhow!(e));
            }            Action::ClickAt(x, y) => {
                bring_forward(&snap.window);
                mouse().click(&at(*x, *y)?)?
            }
            Action::DoubleClickAt(x, y) => mouse().double_click(&at(*x, *y)?)?,
            Action::RightClickAt(x, y) => mouse().right_click(&at(*x, *y)?)?,
            Action::Hover(x, y) => mouse().move_to(&at(*x, *y)?)?,
            Action::Drag(x1, y1, x2, y2) => {
                let (a, b) = (at(*x1, *y1)?, at(*x2, *y2)?);
                // Synthetic input goes to whatever is under the pointer.
                bring_forward(&snap.window);
                vision::drag((a.get_x(), a.get_y()), (b.get_x(), b.get_y()))?;
            }
            Action::Scroll(x, y, n) => {
                let p = at(*x, *y)?;
                vision::wheel(p.get_x(), p.get_y(), *n)?;
            }
            Action::TypeText(text) => type_lines(text)?,
        }
        Ok(Outcome::Ok)
    }
}

impl Backend {
    /// Pick a dropdown's option by name. Chrome's <select> takes a Value
    /// pattern write, reports success and changes nothing ("set Billing
    /// period Yearly" stayed Monthly), so select the option element instead.
    fn choose_option(&self, combo: &UIElement, option: &str) -> Result<()> {
        let want = option.trim().to_lowercase();
        let expander = combo.get_pattern::<UIExpandCollapsePattern>().ok();
        if let Some(x) = &expander {
            let _ = x.expand();
            std::thread::sleep(Duration::from_millis(150));
        }
        let all = combo.find_all(TreeScope::Descendants, &self.automation.create_true_condition()?).unwrap_or_default();
        let named: Vec<(String, &UIElement)> = all.iter().filter_map(|o| o.get_name().ok().map(|n| (n.trim().to_lowercase(), o))).filter(|(n, _)| !n.is_empty()).collect();
        let pick = named.iter().find(|(n, _)| *n == want).or_else(|| named.iter().find(|(n, _)| n.contains(&want) || (want.contains(n.as_str()) && n.len() >= 3)));
        let result = match pick {
            Some((_, o)) => match o.get_pattern::<UISelectionItemPattern>() {
                Ok(s) => s.select().map_err(|e| anyhow!("selecting \"{option}\": {e}")),
                Err(_) => click(o),
            },
            None => {
                // Not a list we can see into (an editable combo box): write it.
                let written = combo.get_pattern::<UIValuePattern>().and_then(|v| v.set_value(option).and_then(|_| v.get_value()));
                match written {
                    Ok(now) if now.trim().eq_ignore_ascii_case(option.trim()) => Ok(()),
                    _ => {
                        let names: Vec<&str> = named.iter().map(|(n, _)| n.as_str()).take(12).collect();
                        Err(anyhow!("no option \"{option}\" in the list (options: {})", names.join(", ")))
                    }
                }
            }
        };
        if let Some(x) = &expander {
            let _ = x.collapse();
        }
        result
    }
}

/// Create a UI Automation client. `UIAutomation::new` puts the calling thread's
/// COM in multithreaded mode and fails if something else (e.g. an audio
/// library) already chose single-threaded mode on this thread; COM is usable
/// either way, so fall back to creating the client directly.
pub fn new_automation() -> Result<UIAutomation> {
    let automation = match UIAutomation::new() {
        Ok(a) => a,
        Err(_) => UIAutomation::new_direct()?,
    };
    // Give up on unresponsive windows quickly. The defaults wait for minutes
    // on apps that never answer (full-screen games, hung windows), which froze
    // every snapshot of such a window.
    use windows::Win32::UI::Accessibility::{IUIAutomation, IUIAutomation2};
    use windows::core::Interface;
    if let Ok(a2) = automation.as_ref().cast::<IUIAutomation2>() {
        unsafe {
            let _ = a2.SetConnectionTimeout(2000);
            let _ = a2.SetTransactionTimeout(3000);
        }
    }
    let _: &IUIAutomation = automation.as_ref();
    Ok(automation)
}

/// All of these virtual-key codes are held right now (a push-to-talk combo).
/// Polling avoids a keyboard hook.
pub fn keys_down(vks: &[u16]) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    !vks.is_empty() && vks.iter().all(|vk| unsafe { GetAsyncKeyState(*vk as i32) as u16 & 0x8000 != 0 })
}

/// Chromium keeps the page of a tab you left in the tree, not marked
/// off-screen and still "focused" (seen: GitHub's whole page ahead of the
/// Hacker News tab in front, 4.5k characters). Keep only the pages whose
/// title starts the window's ("Hacker News - Google Chrome"), and of those
/// (two tabs of one site) the last: the active tab's comes after the stale
/// ones. If none matches, the last page.
fn drop_background_pages(root: &mut UiNode, window_title: &str) {
    fn pages(n: &UiNode, out: &mut Vec<(usize, String)>) {
        if n.role == "Document" {
            out.push((n.id, n.name.trim().to_lowercase()));
            return;
        }
        n.children.iter().for_each(|c| pages(c, out));
    }
    fn remove(n: &mut UiNode, drop: &[usize]) {
        n.children.retain(|c| !drop.contains(&c.id));
        n.children.iter_mut().for_each(|c| remove(c, drop));
    }
    let mut found = Vec::new();
    pages(root, &mut found);
    if found.len() < 2 {
        return;
    }
    let title = window_title.to_lowercase();
    let matches = |name: &str| !name.is_empty() && title.starts_with(name);
    let Some(keep) = found.iter().rev().find(|(_, n)| matches(n)).or(found.last()).map(|(id, _)| *id) else { return };
    let drop: Vec<usize> = found.iter().map(|(id, _)| *id).filter(|id| *id != keep).collect();
    remove(root, &drop);
}

/// Give the window keyboard focus only if another app is in front. UI
/// Automation's SetFocus on a window that already has it resets focus to the
/// window itself: in Chrome that took it away from the page, so Figma never
/// saw the Delete key meant for the layer just selected.
fn bring_forward(window: &UIElement) {
    let fg = unsafe { GetForegroundWindow() };
    let mut fg_pid = 0u32;
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(fg, Some(&mut fg_pid));
    }
    if fg.is_invalid() || window.get_process_id().ok() != Some(fg_pid) {
        let _ = window.set_focus();
    }
}

/// Top-level windows front to back, with their titles: visible, titled,
/// not cloaked (suspended Store apps), not Wingsuit's own; minimized ones
/// only if `include_minimized`.
///
/// Plain Win32, no UI Automation: walking the desktop through UIA asked
/// every window (Wingsuit's own overlays included, whose threads are often
/// busy) and cost 230-480 ms per command in the app.
fn desktop_windows(include_minimized: bool) -> Vec<(windows::Win32::Foundation::HWND, String)> {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible};
    unsafe extern "system" fn collect(hwnd: HWND, lp: LPARAM) -> windows::core::BOOL {
        unsafe { (*(lp.0 as *mut Vec<HWND>)).push(hwnd) };
        true.into()
    }
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut all as *mut Vec<HWND> as isize));
    }
    let me = std::process::id();
    let mut out = Vec::new();
    for hwnd in all {
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || (!include_minimized && IsIconic(hwnd).as_bool()) {
                continue;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == me {
                continue;
            }
            let mut cloaked = 0u32;
            if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4).is_ok() && cloaked != 0 {
                continue;
            }
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                continue;
            }
            let mut buf = vec![0u16; len as usize + 1];
            let n = GetWindowTextW(hwnd, &mut buf);
            let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
            if !title.trim().is_empty() {
                out.push((hwnd, title));
            }
        }
    }
    out
}

/// A window title that names the app: "Calculator", "Control Panel",
/// "New Tab - Google Chrome" for Google Chrome (every word of the app's name
/// longer than 2 letters, or its last word).
fn title_matches_app(title: &str, app: &str) -> bool {
    let t = title.to_lowercase();
    let words: Vec<String> = app.to_lowercase().split_whitespace().filter(|w| w.len() > 2).map(str::to_owned).collect();
    !words.is_empty() && (words.iter().all(|w| t.contains(w.as_str())) || words.last().is_some_and(|w| t.contains(w.as_str())))
}

/// A Chromium page with content: a Document that has children.
fn has_web_content(node: &UiNode) -> bool {
    (node.role == "Document" && !node.children.is_empty()) || node.children.iter().any(has_web_content)
}

/// Type text, pressing Enter for each new line (typing a bare "\n" isn't
/// reliably a line break in every app). Long text goes out in short chunks,
/// checking the stop button between them: typing a page takes seconds.
fn type_lines(text: &str) -> Result<()> {
    // Several lines: paste them (see clipboard.rs); typing is the fallback.
    if text.trim_end_matches(['\n', '\r']).contains('\n') {
        if stop::requested() {
            bail!("stopped by the user");
        }
        let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        match clipboard::paste(&text, || send_vk_combo(&[0x11], 0x56)) {
            Ok(()) => return Ok(()),
            Err(e) => eprintln!("paste didn't work ({e:#}): typing instead"),
        }
    }
    let kb = Keyboard::default();
    for (i, line) in text.split('\n').enumerate() {
        if stop::requested() {
            bail!("stopped by the user");
        }
        if i > 0 {
            // (Only when pasting didn't work.) Typed characters go in as
            // unicode packets, which the app may handle after an Enter sent
            // right behind them: Notepad reordered lines with no pause.
            std::thread::sleep(Duration::from_millis(ENTER_SETTLE_MS));
            kb.send_keys("{enter}")?;
            std::thread::sleep(Duration::from_millis(ENTER_SETTLE_MS));
        }
        let chars: Vec<char> = line.trim_end_matches('\r').chars().collect();
        for (k, part) in chars.chunks(32).enumerate() {
            if k > 0 && stop::requested() {
                bail!("stopped by the user");
            }
            kb.send_text(&part.iter().collect::<String>())?;
        }
    }
    Ok(())
}

const ENTER_SETTLE_MS: u64 = 40;

/// Instant mouse: the library default animates the cursor for 500 ms and waits
/// 100 ms between events, which made every fallback click cost ~650 ms.
fn mouse() -> Mouse {
    Mouse::new().move_time(0).interval(15)
}

/// Activate an element the cheapest reliable way: patterns first (no cursor
/// movement, works off-screen), then a real mouse click.
fn click(el: &UIElement) -> Result<()> {
    if let Ok(p) = el.get_pattern::<UIInvokePattern>()
        && p.invoke().is_ok()
    {
        return Ok(());
    }
    if let Ok(p) = el.get_pattern::<UITogglePattern>()
        && p.toggle().is_ok()
    {
        return Ok(());
    }
    if let Ok(p) = el.get_pattern::<UISelectionItemPattern>()
        && p.select().is_ok()
    {
        return Ok(());
    }
    if let Ok(p) = el.get_pattern::<UIExpandCollapsePattern>()
        && p.expand().is_ok()
    {
        return Ok(());
    }
    mouse().click(&center(el)?)?;
    Ok(())
}

fn center(el: &UIElement) -> Result<Point> {
    let r = el.get_cached_bounding_rectangle().or_else(|_| el.get_bounding_rectangle())?;
    if r.get_width() <= 0 {
        bail!("element has no on-screen area");
    }
    Ok(Point::new((r.get_left() + r.get_right()) / 2, (r.get_top() + r.get_bottom()) / 2))
}

/// A key combination as virtual keys: modifiers, then the main key. `None`
/// for names we don't map (left to uiautomation's parser).
///
/// Sent through SendInput with scan codes and the extended-key flag where
/// the key has one: the uiautomation crate sends a bare virtual key, which
/// Chrome ignores for Delete (Figma never deleted the selected frame). Zoom
/// keys go out as VK_OEM_PLUS / VK_OEM_MINUS whatever the layout: through
/// characters they break where "=" is Shift+0 (Italian).
fn vk_combo(keys: &[String]) -> Option<(Vec<u16>, u16)> {
    let mut mods = Vec::new();
    let mut main = None;
    for k in keys {
        let k = k.to_lowercase();
        let vk: u16 = match k.as_str() {
            "ctrl" | "control" => {
                mods.push(0x11);
                continue;
            }
            "alt" => {
                mods.push(0x12);
                continue;
            }
            "shift" => {
                mods.push(0x10);
                continue;
            }
            "win" | "windows" | "cmd" | "super" => {
                mods.push(0x5B);
                continue;
            }
            "plus" | "+" | "=" | "equal" | "equals" => 0xBB,
            "minus" | "-" => 0xBD,
            "delete" | "del" => 0x2E,
            "backspace" | "back" => 0x08,
            "enter" | "return" => 0x0D,
            "escape" | "esc" => 0x1B,
            "tab" => 0x09,
            "space" | "spacebar" => 0x20,
            "insert" | "ins" => 0x2D,
            "home" => 0x24,
            "end" => 0x23,
            "pageup" | "pgup" | "page_up" => 0x21,
            "pagedown" | "pgdn" | "page_down" => 0x22,
            "up" | "arrowup" => 0x26,
            "down" | "arrowdown" => 0x28,
            "left" | "arrowleft" => 0x25,
            "right" | "arrowright" => 0x27,
            f if f.len() >= 2 && f.starts_with('f') && f[1..].parse::<u16>().is_ok_and(|n| (1..=24).contains(&n)) => 0x70 + f[1..].parse::<u16>().ok()? - 1,
            c if c.len() == 1 && c.chars().all(|c| c.is_ascii_alphanumeric()) => c.to_ascii_uppercase().as_bytes()[0] as u16,
            _ => return None,
        };
        if main.replace(vk).is_some() {
            return None;
        }
    }
    main.map(|m| (mods, m))
}

/// Keys with the extended-key flag (the navigation block and arrows; right
/// Ctrl/Alt aren't used here).
fn is_extended(vk: u16) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2D | 0x2E | 0x5B)
}

/// Press modifiers + `vk` with SendInput: virtual key, scan code and the
/// extended flag, like a real keyboard.
fn send_vk_combo(mods: &[u16], vk: u16) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAP_VIRTUAL_KEY_TYPE, MapVirtualKeyW, SendInput,
        VIRTUAL_KEY,
    };
    let key = |vk: u16, up: bool| {
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAP_VIRTUAL_KEY_TYPE(0)) } as u16;
        let mut flags = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
        if is_extended(vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } } }
    };
    let mut inputs: Vec<INPUT> = mods.iter().map(|m| key(*m, false)).collect();
    inputs.push(key(vk, false));
    inputs.push(key(vk, true));
    inputs.extend(mods.iter().rev().map(|m| key(*m, true)));
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        bail!("SendInput sent {sent} of {} key events", inputs.len());
    }
    Ok(())
}

/// `["ctrl","shift","s"]` -> `{ctrl}{shift}(s)` (uiautomation's send_keys syntax).
fn key_expression(keys: &[String]) -> String {
    const MODIFIERS: &[&str] = &["ctrl", "control", "alt", "shift", "win", "windows", "cmd", "super"];
    let mut mods = String::new();
    let mut main = String::new();
    for k in keys {
        let k = k.as_str();
        if MODIFIERS.contains(&k) {
            let k = match k {
                "cmd" | "super" => "win",
                other => other,
            };
            mods.push_str(&format!("{{{k}}}"));
        } else if k.chars().count() == 1 {
            main.push_str(k);
        } else {
            match k {
                "escape" => main.push_str("{esc}"),
                "return" => main.push_str("{enter}"),
                other => main.push_str(&format!("{{{other}}}")),
            }
        }
    }
    if mods.is_empty() { main } else { format!("{mods}({main})") }
}

/// A short name with no digits ("Zoom", "Status"): a label that may show a
/// value as its text. Names that already carry a value ("0 characters") don't.
fn is_label_like(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && n.chars().count() <= 20 && n.split_whitespace().count() <= 2 && !n.chars().any(|c| c.is_ascii_digit())
}

fn cached_bool(el: &UIElement, prop: UIProperty) -> bool {
    el.get_cached_property_value(prop).ok().and_then(|v| v.try_into().ok()).unwrap_or(false)
}

fn build_node(
    el: &UIElement,
    table: &mut std::collections::HashMap<usize, UIElement>,
    ids: &mut std::collections::HashMap<String, usize>,
    parent_key: &str,
    depth: usize,
    in_page: bool,
) -> Option<UiNode> {
    if depth > 0 && cached_bool(el, UIProperty::IsOffscreen) {
        return None;
    }
    // Stable identity: the runtime id when the provider gives one, else the
    // path (parent + role + name + sibling position) as a fallback.
    let runtime = el.get_cached_property_value(UIProperty::RuntimeId).map(|v| v.to_string()).unwrap_or_default();
    let role_name = format!(
        "{}|{}",
        el.get_cached_control_type().map(|t| format!("{t:?}")).unwrap_or_default(),
        el.get_cached_name().unwrap_or_default()
    );
    let key = if runtime.len() > 2 && !runtime.contains("EMPTY") {
        runtime
    } else {
        format!("{parent_key}/{role_name}#{}", table.len())
    };
    let next = ids.len() + 1;
    let id = *ids.entry(key.clone()).or_insert(next);
    table.insert(id, el.clone());

    let rect = el
        .get_cached_bounding_rectangle()
        .map(|r| Rect { left: r.get_left(), top: r.get_top(), right: r.get_right(), bottom: r.get_bottom() })
        .unwrap_or_default();
    let secret = cached_bool(el, UIProperty::IsPassword);
    let actionable = el.get_cached_pattern::<UIInvokePattern>().is_ok()
        || el.get_cached_pattern::<UITogglePattern>().is_ok()
        || el.get_cached_pattern::<UISelectionItemPattern>().is_ok()
        || el.get_cached_pattern::<UIExpandCollapsePattern>().is_ok();
    let editable = el.get_cached_pattern::<UIValuePattern>().is_ok();
    let role = el.get_cached_control_type().map(|t| format!("{t:?}")).unwrap_or_else(|_| "Unknown".into());
    // What's written in text fields and documents (never for password fields;
    // not for links and other controls whose "value" is a URL or state).
    let value = if editable && !secret && matches!(role.as_str(), "Edit" | "Document" | "ComboBox") {
        el.get_cached_property_value(UIProperty::ValueValue)
            .ok()
            .and_then(|v| v.try_into().ok())
            .map(|v: String| wingsuit_core::ui::cap_value(&v))
            .unwrap_or_default()
    } else {
        String::new()
    };

    // A label whose visible text isn't its name: Notepad's status bar names
    // its zoom indicator "Zoom" but shows " 110%". Read the text (one live
    // call, only for short label-like names) and show both: "Zoom 110%".
    // Not inside web pages: their text elements are named by their text, and
    // a page has hundreds of them (the live call made a Wikipedia snapshot
    // take ~800 ms).
    let mut name = el.get_cached_name().unwrap_or_default();
    if role == "Text" && !in_page && is_label_like(&name)
        && let Ok(tp) = el.get_cached_pattern::<UITextPattern>()
        && let Ok(text) = tp.get_document_range().and_then(|r| r.get_text(64))
    {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() && !name.to_lowercase().contains(&text.to_lowercase()) && !text.to_lowercase().contains(&name.trim().to_lowercase()) {
            name = format!("{} {text}", name.trim());
        }
    }

    let children = el
        .get_cached_children()
        .unwrap_or_default()
        .iter()
        .filter_map(|c| build_node(c, table, ids, &key, depth + 1, in_page || role == "Document"))
        .collect();

    Some(UiNode {
        id,
        role,
        name,
        rect,
        enabled: el.get_cached_property_value(UIProperty::IsEnabled).ok().and_then(|v| v.try_into().ok()).unwrap_or(true),
        focused: cached_bool(el, UIProperty::HasKeyboardFocus),
        secret,
        actionable,
        editable,
        value,
        children,
    })
}

#[cfg(test)]
mod tests {
    use super::{drop_background_pages, key_expression, vk_combo};
    use wingsuit_core::UiNode;

    fn n(id: usize, role: &str, name: &str, children: Vec<UiNode>) -> UiNode {
        UiNode { id, role: role.into(), name: name.into(), children, ..Default::default() }
    }

    #[test]
    fn titles_name_their_app() {
        use super::title_matches_app as m;
        assert!(m("Calculator", "Calculator"));
        assert!(m("Control Panel", "Control Panel"));
        assert!(m("New Tab - Google Chrome", "Google Chrome"));
        assert!(!m("Untitled - Notepad", "Calculator"));
    }

    #[test]
    fn keeps_only_the_page_in_front() {
        let stale = n(2, "Document", "rust-lang/rust: Empowering everyone", vec![n(3, "Hyperlink", "Code", vec![])]);
        let front = n(5, "Document", "Hacker News", vec![n(6, "Hyperlink", "new", vec![])]);
        let mut root = n(1, "Window", "Hacker News - Google Chrome", vec![stale, n(4, "Pane", "Hacker News - Google Chrome", vec![front])]);
        drop_background_pages(&mut root, "Hacker News - Google Chrome");
        assert_eq!(root.children.len(), 1);
        assert_eq!(root.children[0].children[0].id, 5);
        // Two tabs of the same site: the later one is the tab in front.
        let mut root = n(1, "Window", "Hacker News - Google Chrome", vec![n(2, "Document", "Hacker News", vec![]), n(3, "Document", "Hacker News", vec![])]);
        drop_background_pages(&mut root, "Hacker News - Google Chrome");
        assert_eq!(root.children.iter().map(|c| c.id).collect::<Vec<_>>(), vec![3]);
        // No title match: the last page wins.
        let mut root = n(1, "Window", "Untitled - Google Chrome", vec![n(2, "Document", "a", vec![]), n(3, "Document", "b", vec![])]);
        drop_background_pages(&mut root, "Untitled - Google Chrome");
        assert_eq!(root.children.iter().map(|c| c.id).collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn builds_key_expressions() {
        let k = |s: &[&str]| key_expression(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(k(&["ctrl", "s"]), "{ctrl}(s)");
        assert_eq!(k(&["ctrl", "shift", "esc"]), "{ctrl}{shift}({esc})");
        assert_eq!(k(&["enter"]), "{enter}");
        assert_eq!(k(&["cmd", "a"]), "{win}(a)");
    }

    #[test]
    fn zoom_keys_are_virtual_keys() {
        let o = |s: &[&str]| vk_combo(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(o(&["ctrl", "plus"]), Some((vec![0x11], 0xBB)));
        assert_eq!(o(&["ctrl", "="]), Some((vec![0x11], 0xBB)));
        assert_eq!(o(&["ctrl", "equal"]), Some((vec![0x11], 0xBB)));
        assert_eq!(o(&["ctrl", "minus"]), Some((vec![0x11], 0xBD)));
        assert_eq!(o(&["ctrl", "s"]), Some((vec![0x11], b'S' as u16)));
        assert_eq!(o(&["Delete"]), Some((vec![], 0x2E)));
        assert_eq!(o(&["ctrl", "shift", "f5"]), Some((vec![0x11, 0x10], 0x74)));
        assert_eq!(o(&["ctrl", "a", "b"]), None);
        assert_eq!(o(&["volume_up"]), None);
    }
}
