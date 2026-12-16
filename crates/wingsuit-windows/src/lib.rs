//! Windows backend: reads a window's UI Automation tree in one cached call and
//! executes [`wingsuit_core::Action`]s against it.

#![cfg(windows)]

pub mod apps;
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
    /// Chromium windows whose page never exposed content (e.g. a canvas):
    /// don't wait for it again on every snapshot.
    no_web_content: std::cell::RefCell<std::collections::HashSet<usize>>,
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
        let root = self.automation.get_root_element()?;
        let walker = self.automation.get_control_view_walker()?;
        let mut child = walker.get_first_child(&root).ok();
        while let Some(el) = child {
            if el.get_name().unwrap_or_default().to_lowercase().contains(&needle) {
                return Ok(el);
            }
            child = walker.get_next_sibling(&el).ok();
        }
        bail!("no top-level window title contains \"{needle}\"")
    }

    /// Visible, named top-level windows with their titles.
    pub fn top_level_windows(&self) -> Result<Vec<(String, UIElement)>> {
        let root = self.automation.get_root_element()?;
        let walker = self.automation.get_control_view_walker()?;
        let mut out = Vec::new();
        let mut child = walker.get_first_child(&root).ok();
        while let Some(el) = child {
            let name = el.get_name().unwrap_or_default();
            if !name.trim().is_empty() && !el.is_offscreen().unwrap_or(true) {
                out.push((name, el.clone()));
            }
            child = walker.get_next_sibling(&el).ok();
        }
        Ok(out)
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

    /// The text value of an element in a snapshot (e.g. a browser's address bar).
    pub fn element_value(&self, snap: &WindowSnapshot, id: usize) -> Option<String> {
        let el = snap.elements.get(&id)?;
        let p: UIValuePattern = el.get_pattern().ok()?;
        p.get_value().ok()
    }

    /// Titles of the open app windows (for the model's context).
    pub fn window_titles(&self) -> Vec<String> {
        let me = std::process::id();
        self.top_level_windows()
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, el)| el.get_process_id().unwrap_or(me) != me && !matches!(el.get_classname().unwrap_or_default().as_str(), "Shell_TrayWnd" | "Progman"))
            .map(|(t, _)| t)
            .collect()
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
        let before = self.foreground_window().ok().and_then(|w| w.get_native_window_handle().ok()).map(isize::from);
        apps::launch(&app)?;
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(150));
            if let Ok(fg) = self.foreground_window() {
                let h = fg.get_native_window_handle().ok().map(isize::from);
                if h != before && fg.get_process_id().unwrap_or(0) != std::process::id() && !fg.get_name().unwrap_or_default().is_empty() {
                    // Give the window a moment to build its UI.
                    std::thread::sleep(Duration::from_millis(300));
                    return Ok((app.name, fg));
                }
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
        let mut snap = self.snapshot_once(window)?;
        let chromium = window.get_classname().is_ok_and(|c| c.starts_with("Chrome_WidgetWin"));
        let root = snap.snapshot.root.id;
        if chromium && !has_web_content(&snap.snapshot.root) && !self.no_web_content.borrow().contains(&root) {
            let mut tries = 0;
            while !has_web_content(&snap.snapshot.root) && tries < 8 {
                std::thread::sleep(Duration::from_millis(100));
                snap = self.snapshot_once(window)?;
                tries += 1;
            }
            if !has_web_content(&snap.snapshot.root) {
                self.no_web_content.borrow_mut().insert(root);
            }
        }
        Ok(snap)
    }

    fn snapshot_once(&self, window: &UIElement) -> Result<WindowSnapshot> {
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
        let root = window.build_updated_cache(&req).context("caching window subtree")?;

        let mut elements = std::collections::HashMap::new();
        let mut ids = self.ids.borrow_mut();
        let root_node = build_node(&root, &mut elements, &mut ids, "", 0).ok_or_else(|| anyhow!("window is not visible"))?;
        let snapshot = Snapshot {
            window_title: root.get_cached_name().unwrap_or_default(),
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
            Action::Drag(..) => 1200,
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
                let value: UIValuePattern = e.get_pattern().context("element has no Value pattern; use type")?;
                value.set_value(text)?;
            }
            Action::Key(keys) => {
                let _ = snap.window.set_focus();
                match oem_combo(keys) {
                    Some((mods, vk)) => send_vk_combo(&mods, vk)?,
                    None => Keyboard::default().send_keys(&key_expression(keys))?,
                }
            }
            Action::Wait(ms) => std::thread::sleep(Duration::from_millis(*ms)),
            Action::Say(text) => return Ok(Outcome::Say(text.clone())),
            Action::Expect(text) => return Ok(Outcome::Expect(text.clone())),
            Action::Expand(_) => return Ok(Outcome::Expand(target.ok_or_else(|| anyhow!("expand needs a target"))?)),
            Action::Read(t) => return Ok(Outcome::Read(t.as_ref().and(target))),
            Action::Look => return Ok(Outcome::Look),
            Action::Escalate => return Ok(Outcome::Escalate),
            Action::Ask(q) => return Ok(Outcome::Ask(q.clone())),
            Action::OpenApp(n) => return Ok(Outcome::OpenApp(n.clone())),
            Action::SwitchTo(q) => return Ok(Outcome::SwitchTo(q.clone())),
            Action::Learn(t) => return Ok(Outcome::Learn(t.clone())),
            Action::ClickAt(x, y) => {
                let _ = snap.window.set_focus();
                mouse().click(&at(*x, *y)?)?
            }
            Action::DoubleClickAt(x, y) => mouse().double_click(&at(*x, *y)?)?,
            Action::RightClickAt(x, y) => mouse().right_click(&at(*x, *y)?)?,
            Action::Hover(x, y) => mouse().move_to(&at(*x, *y)?)?,
            Action::Drag(x1, y1, x2, y2) => {
                let (a, b) = (at(*x1, *y1)?, at(*x2, *y2)?);
                // A visible, stepped drag: many apps ignore instant jumps.
                let m = Mouse::new().move_time(250).interval(30);
                m.move_to(&a)?;
                m.drag_to(uiautomation::inputs::MouseButton::LEFT, &b)?;
            }
            Action::Scroll(x, y, n) => {
                let p = at(*x, *y)?;
                vision::wheel(p.get_x(), p.get_y(), *n)?;
            }
            Action::TypeText(text) => type_lines(text)?,
            Action::Done(text) => return Ok(Outcome::Done(text.clone())),
        }
        Ok(Outcome::Ok)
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

/// A Chromium page with content: a Document that has children.
fn has_web_content(node: &UiNode) -> bool {
    (node.role == "Document" && !node.children.is_empty()) || node.children.iter().any(has_web_content)
}

/// Type text, pressing Enter for each new line (typing a bare "\n" isn't
/// reliably a line break in every app).
fn type_lines(text: &str) -> Result<()> {
    let kb = Keyboard::default();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            kb.send_keys("{enter}")?;
        }
        let line = line.trim_end_matches('\r');
        if !line.is_empty() {
            kb.send_text(line)?;
        }
    }
    Ok(())
}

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

/// Ctrl+plus / Ctrl+minus (zoom) as the OEM plus/minus *keys*, whatever the
/// layout: going through characters breaks on layouts where "=" is Shift+0
/// (Italian), and apps listen for VK_OEM_PLUS / VK_OEM_MINUS. `None` for
/// other combinations.
fn oem_combo(keys: &[String]) -> Option<(Vec<u16>, u16)> {
    let mut mods = Vec::new();
    let mut main = None;
    for k in keys {
        match k.as_str() {
            "ctrl" | "control" => mods.push(0x11),
            "alt" => mods.push(0x12),
            "shift" => mods.push(0x10),
            "win" | "windows" | "cmd" | "super" => mods.push(0x5B),
            "plus" | "+" | "=" | "equal" | "equals" => main = Some(0xBB),
            "minus" | "-" => main = Some(0xBD),
            _ => return None,
        }
    }
    main.map(|m| (mods, m))
}

/// Press modifiers + `vk` with SendInput (virtual keys, not characters).
fn send_vk_combo(mods: &[u16], vk: u16) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY};
    let key = |vk: u16, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: 0, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, time: 0, dwExtraInfo: 0 } },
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
    let mut name = el.get_cached_name().unwrap_or_default();
    if role == "Text" && is_label_like(&name)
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
        .filter_map(|c| build_node(c, table, ids, &key, depth + 1))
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
    use super::{key_expression, oem_combo};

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
        let o = |s: &[&str]| oem_combo(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(o(&["ctrl", "plus"]), Some((vec![0x11], 0xBB)));
        assert_eq!(o(&["ctrl", "="]), Some((vec![0x11], 0xBB)));
        assert_eq!(o(&["ctrl", "equal"]), Some((vec![0x11], 0xBB)));
        assert_eq!(o(&["ctrl", "minus"]), Some((vec![0x11], 0xBD)));
        assert_eq!(o(&["ctrl", "s"]), None);
    }
}
