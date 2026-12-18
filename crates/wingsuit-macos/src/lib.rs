//! macOS backend: reads a window's accessibility tree (AXUIElement) and
//! executes [`wingsuit_core::Action`]s against it.
//!
//! Roles are mapped to the same names the Windows backend uses ("Button",
//! "Edit", "MenuItem"…) so the prompt, reflex layer and resolver work
//! unchanged. Coordinates are global display points.

#![cfg(target_os = "macos")]

pub mod apps;
pub mod ax;
pub mod caption;
pub mod events;
pub mod glass;
pub mod glow;
pub mod input;
pub mod speech;
pub mod overlay;
pub mod permissions;
pub mod stop;
pub mod vision;

pub use input::keys_down;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ax::{AxElement, Value};
use core_foundation::array::CFArray;
use core_foundation::base::TCFType;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
pub use wingsuit_core::Outcome;
use wingsuit_core::{Action, Rect, Snapshot, UiNode};

/// Stop reading a window past this many elements (huge web pages, long lists).
const MAX_NODES: usize = 4000;
const MAX_DEPTH: usize = 64;

/// A top-level window of some app.
#[derive(Clone)]
pub struct Window {
    pub el: AxElement,
    pub pid: i32,
}

impl Window {
    pub fn title(&self) -> String {
        self.el.string("AXTitle").unwrap_or_default()
    }

    fn app(&self) -> AxElement {
        AxElement::application(self.pid)
    }

    // The engine was written against UI Automation elements; these mirror
    // the few calls it makes on a window.

    pub fn get_name(&self) -> Result<String> {
        self.el.string("AXTitle").ok_or_else(|| anyhow!("the window has no title"))
    }

    pub fn get_process_id(&self) -> Result<u32> {
        Ok(self.pid as u32)
    }

    /// No window classes on macOS: the app's name instead.
    pub fn get_classname(&self) -> Result<String> {
        self.app().string("AXTitle").ok_or_else(|| anyhow!("unknown app"))
    }
}

/// A snapshot plus the live elements its ids point to.
pub struct WindowSnapshot {
    pub snapshot: Snapshot,
    pub window: Window,
    elements: HashMap<usize, AxElement>,
    /// Elements inside web content (a page in Safari, a web view): focus set
    /// through accessibility reaches the page later than the keys typed next.
    web: HashSet<usize>,
}

pub struct Backend {
    /// Stable ids: element hash -> small number, kept across snapshots.
    ids: RefCell<HashMap<(i32, u64), usize>>,
    attrs: CFArray<CFString>,
}

// Order of `Backend::attrs`.
const ATTRS: &[&str] = &[
    "AXRole", "AXSubrole", "AXTitle", "AXDescription", "AXValue", "AXPosition", "AXSize", "AXEnabled", "AXFocused", "AXChildren",
    "AXPlaceholderValue", "AXSelected",
];

impl Backend {
    /// Fails with instructions when this process has no Accessibility access
    /// (and asks macOS to show its permission dialog).
    pub fn new() -> Result<Self> {
        if !ax::trusted(true) {
            bail!(
                "Wingsuit needs Accessibility access. Open System Settings > Privacy & Security > Accessibility, \
                 turn on the app you're running wingsuit from (your terminal), then run it again."
            );
        }
        // Give up quickly on apps that don't answer.
        AxElement::system_wide().set_timeout(2.0);
        let attrs = CFArray::from_CFTypes(&ATTRS.iter().map(|a| CFString::new(a)).collect::<Vec<_>>());
        Ok(Self { ids: Default::default(), attrs })
    }

    /// Pids of apps with on-screen windows, front to back.
    fn onscreen_pids(&self) -> Vec<i32> {
        use core_graphics::window::{copy_window_info, kCGNullWindowID, kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly};
        let Some(list) = copy_window_info(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID) else {
            return Vec::new();
        };
        let (k_pid, k_layer) = (CFString::new("kCGWindowOwnerPID"), CFString::new("kCGWindowLayer"));
        let me = std::process::id() as i32;
        let mut pids = Vec::new();
        for item in list.iter() {
            let dict: CFDictionary<CFString, core_foundation::base::CFType> =
                unsafe { CFDictionary::wrap_under_get_rule(*item as core_foundation::dictionary::CFDictionaryRef) };
            let num = |k: &CFString| dict.find(k).and_then(|v| v.downcast::<CFNumber>()).and_then(|n| n.to_i64());
            if num(&k_layer) != Some(0) {
                continue;
            }
            if let Some(pid) = num(&k_pid).map(|p| p as i32)
                && pid != me
                && !pids.contains(&pid)
            {
                pids.push(pid);
            }
        }
        pids
    }

    /// Visible, titled top-level windows with their titles, front app first.
    pub fn top_level_windows(&self) -> Result<Vec<(String, Window)>> {
        let mut out = Vec::new();
        for pid in self.onscreen_pids() {
            for el in AxElement::application(pid).children("AXWindows") {
                if el.boolean("AXMinimized").unwrap_or(false) {
                    continue;
                }
                let title = el.string("AXTitle").unwrap_or_default();
                if !title.trim().is_empty() {
                    out.push((title, Window { el, pid }));
                }
            }
        }
        Ok(out)
    }

    /// Top-level window whose title (or app name) contains `needle`
    /// (case-insensitive).
    pub fn find_window(&self, needle: &str) -> Result<Window> {
        let needle = needle.to_lowercase();
        let wins = self.top_level_windows()?;
        if let Some((_, w)) = wins.iter().find(|(t, _)| t.to_lowercase().contains(&needle)) {
            return Ok(w.clone());
        }
        // Many Mac windows are titled after the document, not the app.
        wins.into_iter()
            .find(|(_, w)| self.process_name(w).contains(&needle))
            .map(|(_, w)| w)
            .ok_or_else(|| anyhow!("no window title or app name contains \"{needle}\""))
    }

    /// Process id of the frontmost app.
    pub fn frontmost_pid(&self) -> Option<i32> {
        AxElement::system_wide()
            .attr("AXFocusedApplication")
            .and_then(Value::element)
            .map(|a| a.pid())
            // Not always answered: the front-most on-screen window's owner.
            .or_else(|| self.onscreen_pids().into_iter().next())
    }

    /// The focused window of the frontmost app.
    pub fn foreground_window(&self) -> Result<Window> {
        let pid = self.frontmost_pid().ok_or_else(|| anyhow!("no frontmost app"))?;
        let app = AxElement::application(pid);
        let el = app
            .attr("AXFocusedWindow")
            .and_then(Value::element)
            .or_else(|| app.attr("AXMainWindow").and_then(Value::element))
            .or_else(|| app.children("AXWindows").into_iter().next())
            .ok_or_else(|| anyhow!("the frontmost app has no window"))?;
        Ok(Window { el, pid })
    }

    /// The window to act on: the frontmost one.
    pub fn target_window(&self) -> Result<Window> {
        self.foreground_window()
    }

    /// App name, lowercase ("safari", "calculator").
    pub fn process_name(&self, w: &Window) -> String {
        w.app().string("AXTitle").unwrap_or_default().to_lowercase()
    }

    pub fn same_process(&self, a: &Window, b: &Window) -> bool {
        a.pid == b.pid
    }

    /// Bring a window to the front (un-minimizing it first).
    pub fn activate(&self, w: &Window) -> Result<()> {
        if w.el.boolean("AXMinimized").unwrap_or(false) {
            let _ = w.el.set_bool("AXMinimized", false);
            std::thread::sleep(Duration::from_millis(300));
        }
        let _ = w.app().set_bool("AXFrontmost", true);
        if !self.wait_frontmost(w.pid, 150) {
            // macOS can refuse activation requested by a background process;
            // asking Launch Services to open the (running) app always works.
            if let Some(bundle) = bundle_path(w.pid) {
                let _ = std::process::Command::new("open").arg("-a").arg(&bundle).status();
            }
        }
        let _ = w.el.perform("AXRaise");
        let _ = w.el.set_bool("AXMain", true);
        if !self.wait_frontmost(w.pid, 1000) {
            bail!("couldn't bring \"{}\" to the front", w.title());
        }
        Ok(())
    }

    fn wait_frontmost(&self, pid: i32, ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            if self.frontmost_pid() == Some(pid) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Mouse input lands on whatever is on top: only click when the target
    /// app is in front.
    fn ensure_front(&self, w: &Window) -> Result<()> {
        if self.frontmost_pid() == Some(w.pid) { Ok(()) } else { self.activate(w) }
    }

    /// Bring the open window best matching `query` to the front.
    pub fn switch_to(&self, query: &str) -> Result<Window> {
        let q = query.trim().trim_matches('"');
        let w = self.find_window(q)?;
        self.activate(&w)?;
        Ok(w)
    }

    /// Launch an app by name and return its window once it appears (up to ~6 s).
    pub fn open_app(&self, name: &str) -> Result<(String, Window)> {
        let status = std::process::Command::new("open").args(["-a", name]).status().context("running open")?;
        if !status.success() {
            bail!("no app called \"{name}\"");
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(6) {
            std::thread::sleep(Duration::from_millis(150));
            if let Ok(fg) = self.foreground_window() {
                let app = self.process_name(&fg);
                if app.contains(&name.to_lowercase()) || name.to_lowercase().contains(&app) && !app.is_empty() {
                    std::thread::sleep(Duration::from_millis(200));
                    return Ok((fg.app().string("AXTitle").unwrap_or_else(|| name.to_string()), fg));
                }
            }
        }
        Err(anyhow!("{name} started but no window appeared"))
    }

    /// Titles of the open app windows.
    pub fn window_titles(&self) -> Vec<String> {
        self.top_level_windows().unwrap_or_default().into_iter().map(|(t, _)| t).collect()
    }

    /// The same number for the same window across reads (to tell which
    /// windows are new since some earlier moment).
    pub fn window_key(&self, w: &Window) -> u64 {
        (w.pid as u64) << 32 ^ w.el.hash()
    }

    /// Close a window, discarding unsaved changes: the eval's cleanup of the
    /// test documents it made. Saves nothing.
    pub fn close_window(&self, w: &Window) -> Result<()> {
        let button = w.el.attr("AXCloseButton").and_then(Value::element).ok_or_else(|| anyhow!("no close button"))?;
        button.perform("AXPress")?;
        let gone = || w.el.string("AXRole").is_none();
        let deadline = Instant::now() + Duration::from_millis(2000);
        let mut answered = false;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            if gone() {
                return Ok(());
            }
            if !answered && Self::sheet(w).is_some() {
                if !self.confirm_close(w) {
                    bail!("it asked something on close; left open");
                }
                answered = true;
            }
        }
        if gone() { Ok(()) } else { bail!("it didn't close") }
    }

    /// Answer the prompt closing a window or tab put up, discarding what it
    /// would keep: a save sheet's "Delete"/"Don't Save" (by identifier, so
    /// it doesn't depend on the system language), or the default button of
    /// a two-button alert ("Close this page? You entered text", "Close 12
    /// tabs?"). Anything else is cancelled. Returns whether it confirmed.
    pub fn confirm_close(&self, w: &Window) -> bool {
        let Some(sheet) = Self::sheet(w) else { return false };
        let mut buttons = Vec::new();
        collect_buttons(&sheet, 0, &mut buttons);
        let button = |a: &str| sheet.attr(a).and_then(Value::element);
        let confirm = buttons.iter().find(|b| b.string("AXIdentifier").as_deref() == Some("DontSaveButton")).cloned().or_else(|| {
            let (default, cancel) = (button("AXDefaultButton")?, button("AXCancelButton")?);
            (buttons.len() == 2 && default.hash() != cancel.hash()).then_some(default)
        });
        if let Some(b) = confirm {
            return b.perform("AXPress").is_ok();
        }
        if let Some(c) = button("AXCancelButton") {
            let _ = c.perform("AXPress");
        }
        false
    }

    fn sheet(w: &Window) -> Option<AxElement> {
        w.el.children("AXChildren").into_iter().find(|c| c.string("AXRole").as_deref() == Some("AXSheet"))
    }

    /// Whether the process started at or after `since` (so the caller launched it).
    pub fn started_since(&self, pid: u32, since: std::time::SystemTime) -> bool {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let n = unsafe { libc::proc_pidinfo(pid as i32, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut libc::c_void, size) };
        if n != size {
            return false;
        }
        let started = std::time::UNIX_EPOCH + Duration::from_secs(info.pbi_start_tvsec) + Duration::from_micros(info.pbi_start_tvusec);
        started >= since
    }

    /// Quit an app that has no windows left (Mac apps keep running after
    /// their last window closes). One with windows is left alone: they could
    /// hold unsaved work.
    pub fn quit_app(&self, pid: u32) -> Result<()> {
        if !AxElement::application(pid as i32).children("AXWindows").is_empty() {
            bail!("it still has windows open");
        }
        if unsafe { libc::kill(pid as i32, libc::SIGTERM) } != 0 {
            let e = std::io::Error::last_os_error();
            // Already gone (it quit with its last window).
            if e.raw_os_error() != Some(libc::ESRCH) {
                bail!("{e}");
            }
        }
        Ok(())
    }

    /// The text value of an element in a snapshot (never for password fields).
    pub fn element_value(&self, snap: &WindowSnapshot, id: usize) -> Option<String> {
        if snap.snapshot.find(id).is_some_and(|n| n.secret) {
            return None;
        }
        snap.elements.get(&id)?.string("AXValue")
    }

    /// The app a snapshot's window belongs to (as [`Backend::process_name`]).
    pub fn app_name(&self, snap: &WindowSnapshot) -> String {
        self.process_name(&snap.window)
    }

    /// Text of the selected rows in the window's tables, lists and outlines
    /// (the processes picked in Activity Monitor). Read on demand: only for an
    /// action that would end them.
    pub fn selected_items(&self, snap: &WindowSnapshot) -> Vec<String> {
        fn text(el: &AxElement, depth: usize, out: &mut Vec<String>) {
            for a in ["AXTitle", "AXValue", "AXDescription"] {
                if let Some(s) = el.string(a).filter(|s| !s.trim().is_empty()) {
                    out.push(s);
                }
            }
            if depth < 3 {
                for c in el.children("AXChildren") {
                    text(&c, depth + 1, out);
                }
            }
        }
        fn walk(n: &wingsuit_core::UiNode, snap: &WindowSnapshot, out: &mut Vec<String>) {
            if let Some(el) = snap.elements.get(&n.id) {
                if matches!(n.role.as_str(), "Table" | "Tree" | "List") {
                    for row in el.children("AXSelectedRows").into_iter().chain(el.children("AXSelectedChildren")) {
                        let mut parts = Vec::new();
                        text(&row, 0, &mut parts);
                        out.push(parts.join(" "));
                    }
                } else if matches!(n.role.as_str(), "ListItem" | "TreeItem") && el.boolean("AXSelected") == Some(true) {
                    out.push(n.name.clone());
                }
            }
            n.children.iter().for_each(|c| walk(c, snap, out));
        }
        let mut out = Vec::new();
        walk(&snap.snapshot.root, snap, &mut out);
        out
    }

    /// Read the window's tree. The app's menu bar is added under the window
    /// (top-level menus, plus the items of an open menu).
    pub fn snapshot(&self, w: &Window) -> Result<WindowSnapshot> {
        // Electron apps only expose their content once asked.
        let _ = w.app().set_bool("AXManualAccessibility", true);
        let mut elements = HashMap::new();
        let mut web = HashSet::new();
        let mut ids = self.ids.borrow_mut();
        let window = match (w.el.attr("AXPosition"), w.el.attr("AXSize")) {
            (Some(Value::Point(p)), Some(Value::Size(s))) => Rect { left: p.x as i32, top: p.y as i32, right: (p.x + s.width) as i32, bottom: (p.y + s.height) as i32 },
            _ => Rect::default(),
        };
        // The one element with keyboard focus (AXFocused is set loosely on
        // containers, so it isn't trusted per element).
        let focused = w.app().attr("AXFocusedUIElement").and_then(Value::element);
        let mut walk = Walk { backend: self, pid: w.pid, elements: &mut elements, web: &mut web, ids: &mut ids, window, focused };
        let mut root = walk.node(&w.el, 0, false, false).ok_or_else(|| anyhow!("the window is not readable (closed or not answering)"))?;
        if let Some(bar) = w.app().attr("AXMenuBar").and_then(Value::element)
            && let Some(menu) = walk.node(&bar, 1, true, false)
        {
            root.children.push(menu);
        }
        let snapshot = Snapshot { window_title: root.name.clone(), root, node_count: elements.len() };
        Ok(WindowSnapshot { snapshot, window: w.clone(), elements, web })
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
        let at = |x: f32, y: f32| -> Result<(f64, f64)> {
            let f = frame.ok_or_else(|| anyhow!("pixel actions need a screenshot: use look first"))?;
            let (sx, sy) = f.to_screen(x, y);
            Ok((sx as f64, sy as f64))
        };
        let el = || {
            let id = target.ok_or_else(|| anyhow!("action has no resolved target"))?;
            snap.elements.get(&id).ok_or_else(|| anyhow!("element {id} is not in the snapshot"))
        };
        let node = || target.and_then(|id| snap.snapshot.find(id));
        let center = || -> Result<(f64, f64)> {
            let n = node().ok_or_else(|| anyhow!("action has no resolved target"))?;
            if n.rect.is_empty() {
                bail!("element has no on-screen area");
            }
            let (x, y) = n.rect.center();
            Ok((x as f64, y as f64))
        };
        match action {
            Action::Click(_) => {
                let e = el()?;
                // Rows have no AXPress. Setting AXSelected "succeeds" but apps
                // don't act on it (Finder's sidebar doesn't navigate), so a row
                // on screen gets a real click, like on Windows; AXSelected is
                // only the fallback for rows scrolled out of view.
                let row = matches!(node().map(|n| n.role.as_str()), Some("ListItem" | "TreeItem"));
                let pressed = e.perform("AXPress").is_ok()
                    || (row && center().is_err() && e.set_bool("AXSelected", true).is_ok())
                    || (!row && e.perform("AXPick").is_ok());
                if !pressed {
                    let (x, y) = center()?;
                    self.ensure_front(&snap.window)?;
                    input::click(x, y, input::Button::Left, 1)?;
                }
            }
            Action::DoubleClick(_) => {
                let (x, y) = center()?;
                self.ensure_front(&snap.window)?;
                input::click(x, y, input::Button::Left, 2)?;
            }
            Action::RightClick(_) => {
                let e = el()?;
                if e.perform("AXShowMenu").is_err() {
                    let (x, y) = center()?;
                    self.ensure_front(&snap.window)?;
                    input::click(x, y, input::Button::Right, 1)?;
                }
            }
            Action::Focus(_) => {
                self.focus(snap, el()?, target)?;
            }
            Action::Type { text, .. } => {
                let e = el()?;
                let before = self.field_text(snap, target, e);
                // A click put the caret where it landed: type at the end instead.
                if self.focus(snap, e, target)? && before.as_deref().is_some_and(|b| !b.is_empty()) {
                    input::key_combo(snap.window.pid, &["cmd".into(), "down".into()])?;
                }
                input::type_text(snap.window.pid, text)?;
                self.check_typed(snap, target, e, before.as_deref(), text, false)?;
            }
            Action::Set { text, .. } => {
                let e = el()?;
                // Web fields (Safari) can accept the new value without error and
                // then not change (or change a moment later): check, and fall
                // back to select-all + typing.
                // (Read first: a set that didn't take may still change the
                // field, e.g. Chromium's address bar autocompleting it.)
                let before = self.field_text(snap, target, e);
                let ok = e.set_string("AXValue", text).is_ok() && wait_until(SET_WAIT, || e.string("AXValue").is_some_and(|v| set_took(before.as_deref(), &v, text)));
                if !ok {
                    self.focus(snap, e, target)?;
                    input::key_combo(snap.window.pid, &["cmd".into(), "a".into()])?;
                    if text.is_empty() {
                        input::key_combo(snap.window.pid, &["delete".into()])?;
                    } else {
                        input::type_text(snap.window.pid, text)?;
                    }
                    self.check_typed(snap, target, e, before.as_deref(), text, true)?;
                }
            }
            // Keys and text go to the window's app directly, even if it isn't in front.
            Action::Key(keys) => input::key_combo(snap.window.pid, keys)?,
            Action::TypeText(text) => input::type_text(snap.window.pid, text)?,
            Action::Wait(ms) => std::thread::sleep(Duration::from_millis(*ms)),
            Action::Say(_) | Action::Expect(_) | Action::Expand(_) | Action::Read(_) | Action::Look | Action::Zoom(..) | Action::Escalate | Action::Ask(_) | Action::OpenApp(_) | Action::SwitchTo(_) | Action::Learn(_) | Action::Done(_) => {
                return Outcome::of_meta(action, target).unwrap_or(Ok(Outcome::Ok)).map_err(|e| anyhow!(e));
            }            Action::ClickAt(x, y) | Action::DoubleClickAt(x, y) | Action::RightClickAt(x, y) => {
                let (px, py) = at(*x, *y)?;
                self.ensure_front(&snap.window)?;
                let (button, count) = match action {
                    Action::DoubleClickAt(..) => (input::Button::Left, 2),
                    Action::RightClickAt(..) => (input::Button::Right, 1),
                    _ => (input::Button::Left, 1),
                };
                input::click(px, py, button, count)?;
            }
            Action::Hover(x, y) => {
                let (px, py) = at(*x, *y)?;
                input::move_to(px, py)?;
            }
            Action::Drag(x1, y1, x2, y2) => {
                let (a, b) = (at(*x1, *y1)?, at(*x2, *y2)?);
                self.ensure_front(&snap.window)?;
                input::drag(a, b)?;
            }
            Action::Scroll(x, y, n) => {
                let (px, py) = at(*x, *y)?;
                self.ensure_front(&snap.window)?;
                input::scroll(px, py, *n)?;
            }
        }
        Ok(Outcome::Ok)
    }
}

/// How long a value set through accessibility may take to show.
const SET_WAIT: Duration = Duration::from_millis(120);
/// How long keyboard focus may take to move after asking for it.
const FOCUS_WAIT: Duration = Duration::from_millis(300);
/// How long typed text may take to show in the field's value.
const TYPED_WAIT: Duration = Duration::from_millis(400);

/// Poll `f` every 10 ms until it holds or `limit` passes.
fn wait_until(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether typing `text` into a field that read `before` shows in what it
/// reads now (`replace`: after select-all). Lenient: fields reformat what's
/// typed, so any change counts; only a field that didn't change at all (and
/// doesn't already read the text) means the keys went somewhere else.
/// A field that reads the text after typing has it, even when it reads more:
/// a browser address bar completes what's typed inline ("search.google.com/
/// search-console" reads "…/search-console?resource_id=…", the same before
/// and after a retype, and was reported as typed somewhere else).
/// Unreadable values can't be checked and pass.
fn landed(before: Option<&str>, after: Option<&str>, text: &str, replace: bool) -> bool {
    let (Some(before), Some(after)) = (before, after) else { return true };
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let (before, after, text) = (norm(before), norm(after), norm(text));
    after != before || (after.contains(&text) && (!replace || !text.is_empty() || after.is_empty()))
}

/// Whether a value set through accessibility took: the field reads the text,
/// or (changed from `before`) starts with it, the rest being an inline
/// completion. A field that didn't change and only starts with the text
/// (setting "hello" on "hello world") didn't take.
fn set_took(before: Option<&str>, now: &str, text: &str) -> bool {
    now == text || (!text.is_empty() && before != Some(now) && now.to_lowercase().starts_with(&text.to_lowercase()))
}

impl Backend {
    /// Give an element keyboard focus, and make sure it has it before keys
    /// are typed: they go to the app's focused element, and in web content
    /// a focus change requested through accessibility lands after keys sent
    /// right away (the name went into the Email field, the field it replaced).
    /// So web fields on screen get a real click (it reaches the page before
    /// the keys that follow), and focus is confirmed through the app's
    /// focused element, not the element's own AXFocused (which said yes
    /// before the page had moved focus). Returns whether it clicked.
    fn focus(&self, snap: &WindowSnapshot, el: &AxElement, target: Option<usize>) -> Result<bool> {
        let w = &snap.window;
        let app = w.app();
        let app_focus = || app.attr("AXFocusedUIElement").and_then(Value::element).is_some_and(|f| f == *el);
        if app_focus() {
            return Ok(false);
        }
        let web = target.is_some_and(|id| snap.web.contains(&id));
        let center = target.and_then(|id| snap.snapshot.find(id)).filter(|n| !n.rect.is_empty()).map(|n| {
            let (x, y) = n.rect.center();
            (x as f64, y as f64)
        });
        let click = |(x, y): (f64, f64)| -> Result<bool> {
            self.ensure_front(w)?;
            input::click(x, y, input::Button::Left, 1)?;
            // Once the page reports the new focus it has handled the click,
            // so the keys typed next go to the field.
            wait_until(FOCUS_WAIT, app_focus);
            Ok(true)
        };
        if web && let Some(p) = center {
            return click(p);
        }
        // Native views apply focus right away; some report it only on the
        // element itself (the app's focused element is a child of it).
        let took = el.set_bool("AXFocused", true).is_ok()
            && wait_until(FOCUS_WAIT, || app_focus() || (!web && el.boolean("AXFocused").unwrap_or(false)));
        if took {
            return Ok(false);
        }
        match center {
            Some(p) => click(p),
            None => Err(anyhow!("can't focus this element (scrolled out of view?)")),
        }
    }

    /// A field's current text for checking typing (never a secret field's).
    fn field_text(&self, snap: &WindowSnapshot, target: Option<usize>, el: &AxElement) -> Option<String> {
        if target.and_then(|id| snap.snapshot.find(id)).is_some_and(|n| n.secret) {
            return None;
        }
        el.string("AXValue")
    }

    /// After typing into a field: fail if the field didn't change, so the
    /// model hears the text went elsewhere instead of "ok".
    fn check_typed(&self, snap: &WindowSnapshot, target: Option<usize>, el: &AxElement, before: Option<&str>, text: &str, replace: bool) -> Result<()> {
        if before.is_none() {
            return Ok(());
        }
        let mut now = None;
        let ok = wait_until(TYPED_WAIT, || {
            now = self.field_text(snap, target, el);
            landed(before, now.as_deref(), text, replace)
        });
        if !ok {
            bail!("typed, but the field still reads {:?}: the text went somewhere else (check the other fields)", now.unwrap_or_default());
        }
        Ok(())
    }
}

/// The .app bundle a process runs from.
fn bundle_path(pid: i32) -> Option<String> {
    let mut buf = vec![0u8; 4096];
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    let path = String::from_utf8_lossy(&buf[..n as usize]).to_string();
    path.find(".app/").map(|i| path[..i + 4].to_string())
}

struct Walk<'a> {
    backend: &'a Backend,
    pid: i32,
    elements: &'a mut HashMap<usize, AxElement>,
    web: &'a mut HashSet<usize>,
    ids: &'a mut HashMap<(i32, u64), usize>,
    window: Rect,
    focused: Option<AxElement>,
}

impl Walk<'_> {
    /// One element and its subtree. `menu`: inside the menu bar, where only
    /// top-level menus and open menus are read (closed menus hold hundreds
    /// of items). `web`: inside web content.
    fn node(&mut self, el: &AxElement, depth: usize, menu: bool, web: bool) -> Option<UiNode> {
        if depth > MAX_DEPTH || self.elements.len() >= MAX_NODES {
            return None;
        }
        let mut v = el.attrs(&self.backend.attrs).into_iter();
        let mut next = || v.next().flatten();
        let ax_role = next().and_then(Value::str)?;
        let subrole = next().and_then(Value::str).unwrap_or_default();
        let title = next().and_then(Value::str).unwrap_or_default();
        let desc = next().and_then(Value::str).unwrap_or_default();
        let value = next();
        let pos = next();
        let size = next();
        let enabled = next().and_then(Value::bool).unwrap_or(true);
        let _focused_attr = next();
        let focused = self.focused.as_ref().is_some_and(|f| f == el);
        let children = next().map(Value::elements).unwrap_or_default();
        let placeholder = next().and_then(Value::str).unwrap_or_default();
        let selected = next().and_then(Value::bool).unwrap_or(false);

        let rect = match (pos, size) {
            (Some(Value::Point(p)), Some(Value::Size(s))) => Rect {
                left: p.x.round() as i32,
                top: p.y.round() as i32,
                right: (p.x + s.width).round() as i32,
                bottom: (p.y + s.height).round() as i32,
            },
            _ => Rect::default(),
        };
        // Scrolled out of the window: skip (like UI Automation's IsOffscreen).
        if depth > 0 && !menu && !self.window.is_empty() && !rect.is_empty() && !intersects(&rect, &self.window) {
            return None;
        }
        let mut role = role_name(&ax_role, &subrole);
        // Menu separators: unnamed, disabled items.
        if ax_role == "AXMenuItem" && title.trim().is_empty() && !enabled {
            role = "Separator";
        }
        let secret = subrole == "AXSecureTextField";
        let value_text = match value {
            Some(Value::Str(s)) if !secret => s,
            _ => String::new(),
        };
        let name = if matches!(role, "Text" | "Heading") {
            // Static text carries its text as the value (a calculator's display
            // is "Edit field" by description and "42" by value).
            first_non_empty(&[&value_text, &title, &desc])
        } else {
            first_non_empty(&[&title, &desc, if role == "Edit" { &placeholder } else { "" }, window_button(&subrole), input_name(&ax_role, &subrole)])
        };
        let name: String = if name.chars().count() > 200 { name.chars().take(200).collect::<String>() + "…" } else { name };

        let key = (self.pid, el.hash());
        let next_id = self.ids.len() + 1;
        let id = *self.ids.entry(key).or_insert(next_id);
        self.elements.insert(id, el.clone());
        let web = web || ax_role == "AXWebArea";
        if web {
            self.web.insert(id);
        }

        let mut node = UiNode {
            id,
            role: role.to_string(),
            name,
            rect,
            enabled,
            focused,
            secret,
            actionable: matches!(role, "Button" | "CheckBox" | "RadioButton" | "TabItem" | "ComboBox" | "MenuItem" | "Hyperlink" | "ListItem" | "TreeItem"),
            editable: role == "Edit" || ax_role == "AXComboBox",
            // What's written in text fields (never for secret ones).
            value: if (role == "Edit" || ax_role == "AXComboBox") && !secret { wingsuit_core::ui::cap_value(&value_text) } else { String::new() },
            children: Vec::new(),
        };
        // In the menu bar: the bar's items, and the contents of an open menu.
        let named_by_child = node.actionable && node.name.is_empty();
        let descend = !menu || ax_role == "AXMenuBar" || (ax_role == "AXMenuBarItem" && selected) || ax_role == "AXMenu" || (ax_role == "AXMenuItem" && selected);
        if descend {
            for c in &children {
                if let Some(n) = self.node(c, depth + 1, menu, web) {
                    node.children.push(n);
                }
            }
        }
        // Rows and cells keep their label in a child text ("Downloads" in
        // Finder's sidebar): name the clickable item after it.
        if named_by_child && let Some(t) = first_text(&node, 3) {
            node.name = t;
        }
        Some(node)
    }
}

/// Unlabeled text inputs (TextEdit's document) get a readable name, so the
/// model doesn't call them by their role ("Edit"), which is also a menu.
pub(crate) fn input_name(role: &str, subrole: &str) -> &'static str {
    match (role, subrole) {
        ("AXTextArea", _) => "Text area",
        (_, "AXSearchField") => "Search field",
        (_, "AXSecureTextField") => "Password field",
        ("AXTextField", _) => "Text field",
        _ => "",
    }
}

/// Names for the unlabeled title-bar buttons.
pub(crate) fn window_button(subrole: &str) -> &'static str {
    match subrole {
        "AXCloseButton" => "Close",
        "AXMinimizeButton" => "Minimize",
        "AXZoomButton" => "Zoom",
        "AXFullScreenButton" => "Full screen",
        _ => "",
    }
}

fn first_text(n: &UiNode, depth: usize) -> Option<String> {
    n.children.iter().find_map(|c| {
        if c.role == "Text" && !c.name.trim().is_empty() {
            Some(c.name.clone())
        } else if depth > 0 {
            first_text(c, depth - 1)
        } else {
            None
        }
    })
}

fn intersects(a: &Rect, b: &Rect) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

pub(crate) fn first_non_empty(options: &[&str]) -> String {
    options.iter().map(|s| s.trim()).find(|s| !s.is_empty()).unwrap_or("").to_string()
}

/// AX role -> the role names the rest of Wingsuit uses (UI Automation's).
/// Buttons in an element, a few levels down (a sheet's buttons can sit in a group).
fn collect_buttons(el: &AxElement, depth: usize, out: &mut Vec<AxElement>) {
    if depth > 3 {
        return;
    }
    for c in el.children("AXChildren") {
        if c.string("AXRole").as_deref() == Some("AXButton") {
            out.push(c);
        } else {
            collect_buttons(&c, depth + 1, out);
        }
    }
}

pub(crate) fn role_name(role: &str, subrole: &str) -> &'static str {
    match (role, subrole) {
        ("AXRadioButton", "AXTabButton") => "TabItem",
        ("AXRow", "AXOutlineRow") => "TreeItem",
        ("AXButton" | "AXMenuButton" | "AXDisclosureTriangle" | "AXColorWell", _) => "Button",
        ("AXCheckBox", _) => "CheckBox",
        ("AXRadioButton", _) => "RadioButton",
        ("AXPopUpButton" | "AXComboBox", _) => "ComboBox",
        ("AXTextField" | "AXTextArea" | "AXDateField", _) => "Edit",
        ("AXStaticText", _) => "Text",
        ("AXHeading", _) => "Heading",
        ("AXLink", _) => "Hyperlink",
        ("AXImage", _) => "Image",
        ("AXGroup" | "AXCell", _) => "Group",
        ("AXScrollArea" | "AXSplitGroup" | "AXLayoutArea" | "AXBrowser", _) => "Pane",
        ("AXWebArea", _) => "Document",
        ("AXWindow" | "AXSheet" | "AXDrawer", _) => "Window",
        ("AXToolbar", _) => "ToolBar",
        ("AXTabGroup", _) => "Tab",
        ("AXList" | "AXGrid", _) => "List",
        ("AXOutline", _) => "Tree",
        ("AXTable", _) => "Table",
        ("AXRow", _) => "ListItem",
        ("AXMenuBar", _) => "MenuBar",
        ("AXMenuBarItem" | "AXMenuItem", _) => "MenuItem",
        ("AXMenu", _) => "Menu",
        ("AXSlider" | "AXLevelIndicator", _) => "Slider",
        ("AXIncrementor", _) => "Spinner",
        ("AXSplitter" | "AXValueIndicator", _) => "Thumb",
        ("AXProgressIndicator" | "AXBusyIndicator", _) => "ProgressBar",
        ("AXScrollBar", _) => "ScrollBar",
        _ => "Custom",
    }
}

#[cfg(test)]
mod tests {
    use super::{landed, role_name, set_took};

    #[test]
    fn typing_that_went_elsewhere_is_caught() {
        // The name typed into the Email field: Name didn't change.
        assert!(!landed(Some(""), Some(""), "Ada Lovelace", false));
        assert!(!landed(Some("ada@example.com"), Some("ada@example.com"), "Ada Lovelace", true));
        // Landed, or reformatted by the field.
        assert!(landed(Some(""), Some("Ada Lovelace"), "Ada Lovelace", false));
        assert!(landed(Some("Hello"), Some("Hello world"), " world", false));
        assert!(landed(Some(""), Some("4111 1111"), "41111111", false));
        assert!(landed(Some("old"), Some("new"), "new", true));
        // Already what was asked: nothing to tell.
        assert!(landed(Some("Ada Lovelace"), Some("Ada Lovelace"), "Ada Lovelace", true));
        assert!(landed(Some("x"), Some(""), "", true));
        // Unreadable fields aren't checked.
        assert!(landed(None, Some("a"), "b", false));
        assert!(landed(Some("a"), None, "b", false));
    }

    #[test]
    fn an_inline_completion_counts_as_landed() {
        // Chromium's address bar completes the URL: same value before and after a retype.
        let full = "search.google.com/search-console?resource_id=sc-domain%3Abreef.app";
        assert!(landed(Some(full), Some(full), "search.google.com/search-console", true));
        assert!(landed(Some(""), Some(full), "search.google.com/search-console", true));
        assert!(landed(Some(full), Some(full), "Search.Google.com/search-console", false));
        // Still caught: the field reads something else entirely.
        assert!(!landed(Some("example.com"), Some("example.com"), "search.google.com", true));
    }

    #[test]
    fn a_set_value_with_an_inline_completion_took() {
        let full = "search.google.com/search-console?resource_id=x";
        assert!(set_took(Some(""), full, "search.google.com/search-console"));
        assert!(set_took(Some("old"), "new", "new"));
        // Unchanged and only starting with the text: the set didn't take.
        assert!(!set_took(Some("hello world"), "hello world", "hello"));
        assert!(!set_took(Some("abc"), "abc", "xyz"));
    }

    #[test]
    fn roles_use_the_shared_names() {
        assert_eq!(role_name("AXButton", ""), "Button");
        assert_eq!(role_name("AXTextField", "AXSecureTextField"), "Edit");
        assert_eq!(role_name("AXRadioButton", "AXTabButton"), "TabItem");
        assert_eq!(role_name("AXRow", "AXOutlineRow"), "TreeItem");
        assert_eq!(role_name("AXWhatever", ""), "Custom");
    }
}