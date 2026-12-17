//! Live screen changes as text events: the agent's "video feed" (the macOS
//! side of wingsuit-windows' `events`).
//!
//! An `AXObserver` on the target app turns accessibility notifications into
//! the same short lines the Windows watcher sends, so the engine reads them
//! the same way: `focus -> Edit "Search"`, `changed Text "56"`,
//! `value = hello Edit "To"`, `window opened: Window "Untitled"`,
//! `menu opened: Menu "File"`, `selected = true ListItem "Downloads"`.
//!
//! Threading: one thread per watcher runs its own `CFRunLoop`; the
//! notification callback only queues (no calls into the app, so it never
//! blocks the app's notification delivery). The loop then reads what it
//! needs from the elements (with a short timeout), coalesces and sends.
//! Subscribing is one round trip per notification to the app (a few ms);
//! [`Watcher::start`] returns once they're registered.
//!
//! The watcher follows the front app: when a watched app goes to the
//! background, the app that came forward is watched too (up to
//! [`MAX_FOLLOW`] of them), so a click that opens another app is seen and
//! the next command there reuses the subscription.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use core_foundation::array::CFArray;
use core_foundation::base::{CFTypeID, TCFType};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::runloop::{CFRunLoop, CFRunLoopRunResult, CFRunLoopSource, CFRunLoopSourceRef, kCFRunLoopDefaultMode};
use core_foundation::string::{CFString, CFStringRef};
use core_foundation::{declare_TCFType, impl_TCFType};

use crate::ax::{AXUIElementRef, AxElement, Value};

#[derive(Debug, Clone)]
pub struct UiEvent {
    pub at: Instant,
    pub text: String,
}

/// Apps watched besides the target, following the front app.
pub const MAX_FOLLOW: usize = 3;
/// How long an app may take to answer while subscribing or describing an
/// element (seconds). A hung app must not hold the watcher.
const APP_TIMEOUT: f32 = 0.3;
/// The same text again within this long is dropped (as on Windows).
const SAME_TEXT: Duration = Duration::from_millis(150);
/// At most this many element reads per [`BUDGET_WINDOW`] for the noisy
/// notifications (a page load creates thousands of elements).
/// (Each read is answered on the app's main thread: a loading page
/// shouldn't spend its time answering us.)
const BUDGET: usize = 15;
const BUDGET_WINDOW: Duration = Duration::from_millis(100);

// ---------------------------------------------------------------------------
// AXObserver FFI

#[repr(C)]
pub struct __AXObserver(c_void);
type AXObserverRef = *const __AXObserver;
type Callback = unsafe extern "C" fn(AXObserverRef, AXUIElementRef, CFStringRef, CFDictionaryRef, *mut c_void);

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXObserverGetTypeID() -> CFTypeID;
    fn AXObserverCreateWithInfoCallback(pid: i32, callback: Callback, out: *mut AXObserverRef) -> i32;
    fn AXObserverAddNotification(observer: AXObserverRef, el: AXUIElementRef, notification: CFStringRef, refcon: *mut c_void) -> i32;
    fn AXObserverRemoveNotification(observer: AXObserverRef, el: AXUIElementRef, notification: CFStringRef) -> i32;
    fn AXObserverGetRunLoopSource(observer: AXObserverRef) -> CFRunLoopSourceRef;
}

declare_TCFType!(AxObserver, AXObserverRef);
impl_TCFType!(AxObserver, AXObserverRef, AXObserverGetTypeID);

const ERR_CANNOT_COMPLETE: i32 = -25204;
const ERR_ALREADY_REGISTERED: i32 = -25209;
const ERR_API_DISABLED: i32 = -25211;

// ---------------------------------------------------------------------------
// Notifications

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Note {
    Focus,
    FocusedWindow,
    WindowCreated,
    SheetCreated,
    Destroyed,
    MenuOpened,
    MenuClosed,
    Value,
    Title,
    Created,
    Layout,
    Loaded,
    SelectedChildren,
    SelectedRows,
    RowExpanded,
    RowCollapsed,
    LiveRegion,
    LiveRegionCreated,
    Announcement,
    Activated,
    Deactivated,
}

/// What the watcher subscribes to, and the notification names.
const NOTES: &[(Note, &str)] = &[
    (Note::Focus, "AXFocusedUIElementChanged"),
    (Note::FocusedWindow, "AXFocusedWindowChanged"),
    (Note::WindowCreated, "AXWindowCreated"),
    (Note::SheetCreated, "AXSheetCreated"),
    (Note::Destroyed, "AXUIElementDestroyed"),
    (Note::MenuOpened, "AXMenuOpened"),
    (Note::MenuClosed, "AXMenuClosed"),
    (Note::Value, "AXValueChanged"),
    (Note::Title, "AXTitleChanged"),
    (Note::Created, "AXCreated"),
    (Note::Layout, "AXLayoutChanged"),
    (Note::Loaded, "AXLoadComplete"),
    (Note::SelectedChildren, "AXSelectedChildrenChanged"),
    (Note::SelectedRows, "AXSelectedRowsChanged"),
    (Note::RowExpanded, "AXRowExpanded"),
    (Note::RowCollapsed, "AXRowCollapsed"),
    (Note::LiveRegion, "AXLiveRegionChanged"),
    (Note::LiveRegionCreated, "AXLiveRegionCreated"),
    (Note::Announcement, "AXAnnouncementRequested"),
    (Note::Activated, "AXApplicationActivated"),
    (Note::Deactivated, "AXApplicationDeactivated"),
];

impl Note {
    fn from_name(name: &str) -> Option<Note> {
        NOTES.iter().find(|(_, n)| *n == name).map(|(k, _)| *k)
    }

    /// Notifications that come in bursts (typing, page loads, animations):
    /// the first one is sent at once, repeats on the same element within
    /// the gate are folded into one trailing line with the final state.
    fn gate(self) -> Option<Duration> {
        match self {
            Note::Value | Note::Title | Note::SelectedChildren | Note::SelectedRows | Note::LiveRegion => Some(Duration::from_millis(100)),
            Note::Layout => Some(Duration::from_millis(300)),
            _ => None,
        }
    }

    /// Notifications that may be dropped when too many come at once.
    fn droppable(self) -> bool {
        matches!(self, Note::Value | Note::Title | Note::Created | Note::Layout | Note::LiveRegion | Note::LiveRegionCreated)
    }
}

// ---------------------------------------------------------------------------
// The callback side: queue only.

struct Raw {
    at: Instant,
    note: Note,
    el: AxElement,
    /// An announcement's text.
    info: Option<String>,
}

struct Inbox {
    active: Arc<AtomicBool>,
    queue: Vec<Raw>,
}

thread_local! {
    static INBOX: RefCell<Option<Inbox>> = const { RefCell::new(None) };
}

unsafe extern "C" fn on_notification(_obs: AXObserverRef, element: AXUIElementRef, notification: CFStringRef, info: CFDictionaryRef, _refcon: *mut c_void) {
    let at = Instant::now();
    if element.is_null() || notification.is_null() {
        return;
    }
    INBOX.with(|b| {
        let Ok(mut b) = b.try_borrow_mut() else { return };
        let Some(inbox) = b.as_mut() else { return };
        // Paused: drop without touching the element.
        if !inbox.active.load(Ordering::Relaxed) {
            return;
        }
        let name = unsafe { CFString::wrap_under_get_rule(notification) }.to_string();
        let Some(note) = Note::from_name(&name) else { return };
        let info = (note == Note::Announcement && !info.is_null())
            .then(|| {
                let d: CFDictionary<CFString, core_foundation::base::CFType> = unsafe { CFDictionary::wrap_under_get_rule(info) };
                d.find(CFString::new("AXAnnouncementKey")).and_then(|v| v.downcast::<CFString>()).map(|s| s.to_string())
            })
            .flatten();
        let el = unsafe { AxElement::wrap_under_get_rule(element) };
        inbox.queue.push(Raw { at, note, el, info });
    });
}

// ---------------------------------------------------------------------------
// Text of an element

/// What a line says about an element (role and name, as on Windows).
#[derive(Debug, Default, Clone, PartialEq)]
struct Info {
    ax_role: String,
    role: &'static str,
    name: String,
    secret: bool,
}

fn role_of(ax_role: &str, subrole: &str) -> &'static str {
    if ax_role == "AXApplication" { "Application" } else { crate::role_name(ax_role, subrole) }
}

/// The name an element goes by, as in snapshots: static text by its value.
fn name_of(role: &str, ax_role: &str, subrole: &str, title: &str, desc: &str, value: &str, placeholder: &str) -> String {
    if matches!(role, "Text" | "Heading") {
        crate::first_non_empty(&[value, title, desc])
    } else {
        crate::first_non_empty(&[title, desc, if role == "Edit" { placeholder } else { "" }, crate::window_button(subrole), crate::input_name(ax_role, subrole)])
    }
}

fn clip(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() > n { s.chars().take(n).collect() } else { s.to_string() }
}

/// `Role "name"`, `Role`, or `Role (secret)` (as on Windows).
fn label(i: &Info) -> String {
    if i.secret {
        return format!("{} (secret)", i.role);
    }
    let name = clip(&i.name, 70);
    if name.is_empty() { i.role.to_string() } else { format!("{} \"{name}\"", i.role) }
}

/// A checkbox's AXValue as a toggle state.
fn toggle_word(v: &str) -> &str {
    match v {
        "0" => "Off",
        "1" => "On",
        "2" => "Indeterminate",
        other => other,
    }
}

/// The line for a changed value.
fn value_line(i: &Info, value: Option<&str>) -> String {
    let l = label(i);
    match i.role {
        "Text" | "Heading" => format!("changed {l}"),
        _ if i.secret => format!("value changed {l}"),
        "CheckBox" | "RadioButton" => format!("toggle = {} {l}", toggle_word(value.unwrap_or_default())),
        _ => match value.map(|v| clip(v, 80)).filter(|v| !v.is_empty()) {
            Some(v) => format!("value = {v} {l}"),
            None => format!("changed {l}"),
        },
    }
}

fn info_attrs() -> &'static CFArray<CFString> {
    // (CFArray isn't Sync: one per thread.)
    thread_local! {
        static ATTRS: &'static CFArray<CFString> = Box::leak(Box::new(CFArray::from_CFTypes(
            &["AXRole", "AXSubrole", "AXTitle", "AXDescription", "AXPlaceholderValue"].map(CFString::new),
        )));
    }
    ATTRS.with(|a| *a)
}

/// Read an element's role and name (one round trip, two for text, whose
/// name is its value). Never reads a secret field's value. `None` if the
/// element is gone.
fn read(el: &AxElement) -> Option<(Info, Option<String>)> {
    el.set_timeout(APP_TIMEOUT);
    let mut v = el.attrs(info_attrs()).into_iter();
    let mut next = || v.next().flatten().and_then(Value::str).unwrap_or_default();
    let (ax_role, subrole, title, desc, placeholder) = (next(), next(), next(), next(), next());
    if ax_role.is_empty() {
        return None;
    }
    let role = role_of(&ax_role, &subrole);
    let secret = subrole == "AXSecureTextField";
    let value = if secret { None } else { el.attr("AXValue").and_then(Value::str) };
    let name = name_of(role, &ax_role, &subrole, &title, &desc, value.as_deref().unwrap_or_default(), &placeholder);
    Some((Info { ax_role, role, name, secret }, value))
}

/// Rows, cells and menus carry no name of their own: the first text inside
/// (a row), or the parent's title (a menu: its menu bar item).
fn name_from_around(el: &AxElement, i: &mut Info) {
    if !i.name.is_empty() || i.secret {
        return;
    }
    if i.ax_role == "AXMenu" {
        if let Some(p) = el.attr("AXParent").and_then(Value::element) {
            p.set_timeout(APP_TIMEOUT);
            i.name = p.string("AXTitle").unwrap_or_default();
        }
        return;
    }
    i.name = first_text_in(el, 3).unwrap_or_default();
}

/// The page a load finished in, as `Document "title"`: Safari reports it
/// on a group around the web area (seen: "page loaded: Group").
fn page_of(el: &AxElement, i: Info) -> Info {
    if i.ax_role == "AXWebArea" && !i.name.is_empty() {
        return i;
    }
    let doc = |d: Info| Info { role: "Document", ..d };
    if let Some(d) = web_area_in(el, 3).and_then(|w| read(&w)).map(|(d, _)| d).filter(|d| !d.name.is_empty()) {
        return doc(d);
    }
    // Unnamed page: the window's title (Safari's is the page title).
    let title = el.attr("AXWindow").and_then(Value::element).and_then(|w| {
        w.set_timeout(APP_TIMEOUT);
        w.string("AXTitle")
    });
    doc(Info { name: title.unwrap_or_default(), ..i })
}

fn web_area_in(el: &AxElement, depth: usize) -> Option<AxElement> {
    for c in el.children("AXChildren").into_iter().take(8) {
        c.set_timeout(APP_TIMEOUT);
        if c.string("AXRole").as_deref() == Some("AXWebArea") {
            return Some(c);
        }
        if depth > 0
            && let Some(w) = web_area_in(&c, depth - 1)
        {
            return Some(w);
        }
    }
    None
}

fn first_text_in(el: &AxElement, depth: usize) -> Option<String> {
    for c in el.children("AXChildren").into_iter().take(8) {
        c.set_timeout(APP_TIMEOUT);
        if c.string("AXRole").as_deref() == Some("AXStaticText")
            && let Some(t) = c.string("AXValue").filter(|t| !t.trim().is_empty())
        {
            return Some(t);
        }
        if depth > 0
            && let Some(t) = first_text_in(&c, depth - 1)
        {
            return Some(t);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Coalescing

/// Leading + trailing gate per (notification, element): the first change
/// goes out at once; more within the gate give one more line at its end,
/// read then (the final value, not the first keystroke).
#[derive(Default)]
struct Gates {
    open: HashMap<(Note, u64), Gate>,
}

struct Gate {
    until: Instant,
    /// A change that came while the gate was closed: (element, last time).
    pending: Option<(AxElement, Instant)>,
}

impl Gates {
    /// Whether to describe this notification now; if not, it's kept for
    /// the gate's end.
    fn admit(&mut self, note: Note, key: u64, el: &AxElement, at: Instant) -> bool {
        let Some(len) = note.gate() else { return true };
        match self.open.get_mut(&(note, key)) {
            Some(g) if at < g.until => {
                g.pending = Some((el.clone(), at));
                false
            }
            _ => {
                self.open.insert((note, key), Gate { until: at + len, pending: None });
                true
            }
        }
    }

    /// Changes whose gate has ended, to describe now.
    fn due(&mut self, now: Instant) -> Vec<(Note, AxElement, Instant)> {
        let mut out = Vec::new();
        self.open.retain(|(note, _), g| {
            if now < g.until {
                return true;
            }
            if let Some((el, at)) = g.pending.take() {
                out.push((*note, el, at));
                // Re-open: a steady stream gives a line per gate, not per change.
                g.until = now + note.gate().unwrap_or_default();
                return true;
            }
            false
        });
        out
    }

    fn next_due(&self) -> Option<Instant> {
        self.open.values().filter(|g| g.pending.is_some()).map(|g| g.until).min()
    }
}

/// At most [`BUDGET`] reads of droppable notifications per window.
struct Budget {
    since: Instant,
    used: usize,
    dropped: usize,
}

impl Budget {
    fn take(&mut self, now: Instant) -> bool {
        if now.duration_since(self.since) >= BUDGET_WINDOW {
            self.since = now;
            self.used = 0;
        }
        if self.used >= BUDGET {
            self.dropped += 1;
            return false;
        }
        self.used += 1;
        true
    }
}

// ---------------------------------------------------------------------------
// The watcher thread

struct Subscription {
    pid: i32,
    observer: AxObserver,
    source: CFRunLoopSource,
    app: AxElement,
    /// The notifications the app accepted.
    notes: Vec<CFString>,
}

/// Subscribe to `pid`'s notifications on the current thread's run loop.
fn subscribe(pid: i32) -> Result<Subscription> {
    let mut raw: AXObserverRef = std::ptr::null();
    let err = unsafe { AXObserverCreateWithInfoCallback(pid, on_notification, &mut raw) };
    if err != 0 || raw.is_null() {
        bail!("can't observe the app (accessibility error {err})");
    }
    let observer = unsafe { AxObserver::wrap_under_create_rule(raw) };
    let app = AxElement::application(pid);
    app.set_timeout(APP_TIMEOUT);
    let mut notes = Vec::new();
    for (_, name) in NOTES {
        let n = CFString::new(name);
        let err = unsafe { AXObserverAddNotification(raw, app.as_concrete_TypeRef(), n.as_concrete_TypeRef(), std::ptr::null_mut()) };
        match err {
            0 | ERR_ALREADY_REGISTERED => notes.push(n),
            ERR_CANNOT_COMPLETE => bail!("the app didn't answer"),
            ERR_API_DISABLED => bail!("no Accessibility access"),
            // Unsupported by this app: go on without it.
            _ => {}
        }
    }
    if notes.is_empty() {
        bail!("the app sends no accessibility notifications");
    }
    let source = unsafe { CFRunLoopSource::wrap_under_get_rule(AXObserverGetRunLoopSource(raw)) };
    CFRunLoop::get_current().add_source(&source, unsafe { kCFRunLoopDefaultMode });
    Ok(Subscription { pid, observer, source, app, notes })
}

impl Subscription {
    fn end(self, polite: bool) {
        CFRunLoop::get_current().remove_source(&self.source, unsafe { kCFRunLoopDefaultMode });
        // Tell the app to stop sending (releasing the observer also ends it,
        // once the app notices); skipped for an app that stopped answering.
        if polite {
            for n in &self.notes {
                let err = unsafe { AXObserverRemoveNotification(self.observer.as_concrete_TypeRef(), self.app.as_concrete_TypeRef(), n.as_concrete_TypeRef()) };
                if err == ERR_CANNOT_COMPLETE {
                    break;
                }
            }
        }
    }
}

/// Wingsuit itself or a process it started (the overlay host): never
/// followed.
fn ours(pid: i32) -> bool {
    let me = std::process::id() as i32;
    if pid == me {
        return true;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size) };
    n == size && info.pbi_ppid as i32 == me
}

struct Shared {
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// Watched pids, the target first.
    pids: Arc<Mutex<Vec<i32>>>,
}

struct Loop {
    tx: Sender<UiEvent>,
    shared: Shared,
    subs: Vec<Subscription>,
    /// Open windows and sheets with their labels, to say which one closed.
    windows: Vec<(AxElement, String)>,
    gates: Gates,
    budget: Budget,
    last: (String, Instant),
    /// When to look for the app that came forward (and tries left).
    follow: Option<(Instant, u8)>,
}

impl Loop {
    fn send(&mut self, at: Instant, text: String) {
        if self.last.0 == text && at.saturating_duration_since(self.last.1) < SAME_TEXT {
            return;
        }
        self.last = (text.clone(), at);
        let _ = self.tx.send(UiEvent { at, text });
    }

    fn remember_windows(&mut self, app: &AxElement) {
        for w in app.children("AXWindows") {
            if let Some((i, _)) = read(&w) {
                self.windows.push((w, label(&i)));
            }
        }
    }

    fn handle(&mut self, raw: Raw) {
        let Raw { at, note, el, info } = raw;
        match note {
            // A destroyed element can't be read: only known windows are named.
            Note::Destroyed => {
                if let Some(i) = self.windows.iter().position(|(w, _)| *w == el) {
                    let (_, l) = self.windows.remove(i);
                    self.send(at, format!("window closed: {l}"));
                }
                return;
            }
            Note::Deactivated => {
                self.follow = Some((Instant::now() + Duration::from_millis(40), 4));
                return;
            }
            Note::Announcement => {
                if let Some(t) = info.filter(|t| !t.trim().is_empty()) {
                    self.send(at, format!("notification from: Announcement \"{}\"", clip(&t, 80)));
                }
                return;
            }
            _ => {}
        }
        if !self.gates.admit(note, el.hash(), &el, at) {
            return;
        }
        if note.droppable() && !self.budget.take(Instant::now()) {
            return;
        }
        self.describe(note, &el, at);
    }

    fn describe(&mut self, note: Note, el: &AxElement, at: Instant) {
        let Some((mut i, value)) = read(el) else { return };
        let line = match note {
            Note::Focus | Note::FocusedWindow | Note::Activated => {
                // (An open menu takes focus unnamed: "focus -> Menu "File"".)
                if i.ax_role == "AXMenu" {
                    name_from_around(el, &mut i);
                }
                format!("focus -> {}", label(&i))
            }
            Note::WindowCreated | Note::SheetCreated => {
                let l = label(&i);
                self.windows.push((el.clone(), l.clone()));
                format!("window opened: {l}")
            }
            Note::MenuOpened | Note::MenuClosed => {
                name_from_around(el, &mut i);
                format!("menu {}: {}", if note == Note::MenuOpened { "opened" } else { "closed" }, label(&i))
            }
            Note::Value => value_line(&i, value.as_deref()),
            Note::Title => {
                let l = label(&i);
                if let Some(w) = self.windows.iter_mut().find(|(w, _)| w == el) {
                    w.1 = l.clone();
                }
                format!("changed {l}")
            }
            // Unnamed pieces (layout fragments) are noise, as on Windows.
            Note::Created | Note::LiveRegionCreated if !i.name.is_empty() => format!("appeared in {}", label(&i)),
            // A window re-laying itself out says nothing about its contents.
            Note::Layout if !i.name.is_empty() && !matches!(i.role, "Window" | "Application") => format!("rearranged {}", label(&i)),
            Note::Loaded => format!("page loaded: {}", label(&page_of(el, i))),
            Note::SelectedChildren | Note::SelectedRows => {
                let attr = if note == Note::SelectedRows { "AXSelectedRows" } else { "AXSelectedChildren" };
                for item in el.children(attr).into_iter().take(3) {
                    if let Some((mut s, _)) = read(&item) {
                        name_from_around(&item, &mut s);
                        self.send(at, format!("selected = true {}", label(&s)));
                    }
                }
                return;
            }
            Note::RowExpanded | Note::RowCollapsed => {
                name_from_around(el, &mut i);
                format!("expanded state = {} {}", if note == Note::RowExpanded { "Expanded" } else { "Collapsed" }, label(&i))
            }
            Note::LiveRegion => {
                name_from_around(el, &mut i);
                if i.name.is_empty() {
                    return;
                }
                format!("notification from: {}", label(&i))
            }
            _ => return,
        };
        self.send(at, line);
    }

    /// Watch the app that came forward, if it's a new one.
    fn follow_front(&mut self) {
        let Some((when, tries)) = self.follow else { return };
        if Instant::now() < when {
            return;
        }
        self.follow = None;
        let front = AxElement::system_wide().attr("AXFocusedApplication").and_then(Value::element).map(|a| a.pid()).unwrap_or(0);
        let watched = self.subs.iter().any(|s| s.pid == front);
        if front <= 0 || ours(front) || watched {
            // The switch may not have landed yet; a watched app in front
            // reports itself (Activated).
            if !watched && tries > 1 {
                self.follow = Some((Instant::now() + Duration::from_millis(60), tries - 1));
            }
            return;
        }
        let Ok(sub) = subscribe(front) else { return };
        let app = sub.app.clone();
        self.subs.push(sub);
        // Too many: let go of the oldest followed app (never the target).
        if self.subs.len() > 1 + MAX_FOLLOW {
            let old = self.subs.remove(1);
            self.windows.retain(|(w, _)| w.pid() != old.pid);
            old.end(true);
        }
        *self.shared.pids.lock().unwrap() = self.subs.iter().map(|s| s.pid).collect();
        if self.shared.active.load(Ordering::Relaxed) {
            self.describe(Note::Activated, &app, Instant::now());
        }
        self.remember_windows(&app);
    }

    /// How long the run loop may wait for the next notification.
    fn wait(&self) -> Duration {
        let now = Instant::now();
        let mut until = now + Duration::from_millis(250);
        if let Some(t) = self.gates.next_due() {
            until = until.min(t);
        }
        if let Some((t, _)) = self.follow {
            until = until.min(t);
        }
        until.saturating_duration_since(now).max(Duration::from_millis(1))
    }

    fn run(&mut self) {
        while !self.shared.stop.load(Ordering::Relaxed) {
            let r = CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, self.wait(), true);
            if matches!(r, CFRunLoopRunResult::Finished) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let queue = INBOX.with(|b| b.borrow_mut().as_mut().map(|i| std::mem::take(&mut i.queue)).unwrap_or_default());
            let active = self.shared.active.load(Ordering::Relaxed);
            for raw in queue {
                // (Paused while it was queued: drop.)
                if active || raw.note == Note::Destroyed {
                    self.handle(raw);
                }
            }
            for (note, el, at) in self.gates.due(Instant::now()) {
                if active {
                    self.describe(note, &el, at);
                }
            }
            self.follow_front();
        }
        for s in self.subs.drain(..) {
            s.end(true);
        }
    }
}

// ---------------------------------------------------------------------------
// The watcher

/// Subscribes to an app's accessibility notifications until dropped.
///
/// Subscribing costs a round trip per notification to the app (a few ms),
/// and the engine keeps one per app across commands: [`Watcher::pause`]
/// between commands (notifications are dropped unread), [`Watcher::resume`]
/// at the next one.
pub struct Watcher {
    pub rx: Receiver<UiEvent>,
    /// Every app watched (the target and the ones followed to the front).
    pids: Arc<Mutex<Vec<i32>>>,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// Off once the thread has ended.
    alive: Arc<AtomicBool>,
    run_loop: CFRunLoop,
}

impl Watcher {
    pub fn start(window: &crate::Window) -> Result<Self> {
        let pid = window.pid;
        let (tx, rx) = channel::<UiEvent>();
        let (ready_tx, ready_rx) = sync_channel::<Result<CFRunLoop>>(1);
        let active = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let pids = Arc::new(Mutex::new(vec![pid]));
        let shared = Shared { active: active.clone(), stop: stop.clone(), pids: pids.clone() };
        let alive_t = alive.clone();
        std::thread::Builder::new().name("wingsuit-events".into()).spawn(move || {
            INBOX.with(|b| *b.borrow_mut() = Some(Inbox { active: shared.active.clone(), queue: Vec::new() }));
            let sub = match subscribe(pid) {
                Ok(s) => s,
                Err(e) => {
                    alive_t.store(false, Ordering::SeqCst);
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let app = sub.app.clone();
            let mut lp = Loop {
                tx,
                shared,
                subs: vec![sub],
                windows: Vec::new(),
                gates: Gates::default(),
                budget: Budget { since: Instant::now(), used: 0, dropped: 0 },
                last: (String::new(), Instant::now()),
                follow: None,
            };
            let _ = ready_tx.send(Ok(CFRunLoop::get_current()));
            // After answering: the caller doesn't wait for this.
            lp.remember_windows(&app);
            lp.run();
            alive_t.store(false, Ordering::SeqCst);
        })?;
        let run_loop = match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(rl)) => rl,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                return Err(anyhow!("the app didn't answer in time"));
            }
        };
        Ok(Self { rx, pids, active, stop, alive, run_loop })
    }

    /// Whether this watcher sees `window`'s app (the target, or one it
    /// followed to the front) and that app is still running. Notifications
    /// are per app, so any window of it counts.
    pub fn watches(&self, window: &crate::Window) -> bool {
        self.alive.load(Ordering::SeqCst)
            && self.pids.lock().unwrap().contains(&window.pid)
            // A quit app's pid can't be reused this soon, but check it runs.
            && unsafe { libc::kill(window.pid, 0) } == 0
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
        // The thread ends its subscriptions itself (it may wait on the app;
        // the caller doesn't).
        self.stop.store(true, Ordering::SeqCst);
        self.run_loop.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(role: &'static str, name: &str) -> Info {
        Info { ax_role: String::new(), role, name: name.into(), secret: false }
    }

    #[test]
    fn lines_read_like_the_windows_ones() {
        assert_eq!(label(&info("Edit", "Search")), "Edit \"Search\"");
        assert_eq!(label(&info("Group", "")), "Group");
        let secret = Info { secret: true, ..info("Edit", "Password") };
        assert_eq!(label(&secret), "Edit (secret)");
        // Static text: its value is its name ("changed Text "56"").
        assert_eq!(value_line(&info("Text", "56"), Some("56")), "changed Text \"56\"");
        assert_eq!(value_line(&info("Edit", "To"), Some("ada@example.com")), "value = ada@example.com Edit \"To\"");
        assert_eq!(value_line(&secret, Some("hunter2")), "value changed Edit (secret)");
        assert_eq!(value_line(&info("CheckBox", "Terms"), Some("1")), "toggle = On CheckBox \"Terms\"");
        assert_eq!(value_line(&info("Slider", "Volume"), None), "changed Slider \"Volume\"");
        // The engine treats these as state, not text appearing.
        for l in ["focus -> Edit \"Search\"", "toggle = On CheckBox \"Terms\""] {
            assert!(["enabled =", "toggle =", "selected =", "expanded state =", "focus ->"].iter().any(|p| l.starts_with(p)));
        }
    }

    #[test]
    fn names_follow_the_snapshot_rules() {
        assert_eq!(name_of("Text", "AXStaticText", "", "", "Edit field", "42", ""), "42");
        assert_eq!(name_of("Edit", "AXTextField", "", "", "", "typed", "Email"), "Email");
        assert_eq!(name_of("Edit", "AXTextField", "AXSecureTextField", "", "", "", ""), "Password field");
        assert_eq!(name_of("Button", "AXButton", "AXCloseButton", "", "", "", ""), "Close");
        assert_eq!(role_of("AXApplication", ""), "Application");
        assert_eq!(clip(&"x".repeat(100), 70).len(), 70);
    }

    #[test]
    fn every_notification_has_one_name() {
        for (k, n) in NOTES {
            assert_eq!(Note::from_name(n), Some(*k));
        }
        assert_eq!(Note::from_name("AXMoved"), None);
    }

    #[test]
    fn bursts_give_a_first_and_a_last_line() {
        // (Creating an element reference doesn't talk to the app.)
        let el = AxElement::application(1);
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut g = Gates::default();
        // Typing: the first change at once, the rest folded into one.
        assert!(g.admit(Note::Value, 7, &el, t));
        assert!(!g.admit(Note::Value, 7, &el, ms(30)));
        assert!(!g.admit(Note::Value, 7, &el, ms(60)));
        // Another element or notification isn't held up.
        assert!(g.admit(Note::Value, 8, &el, ms(60)));
        assert!(g.admit(Note::Focus, 7, &el, ms(60)));
        assert!(g.due(ms(90)).is_empty());
        assert_eq!(g.next_due(), Some(ms(100)));
        let due = g.due(ms(100));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].2, ms(60));
        // Quiet after that: the gate closes and the next change is immediate.
        assert!(g.due(ms(200)).is_empty());
        assert!(g.admit(Note::Value, 7, &el, ms(210)));
    }

    #[test]
    fn our_own_processes_are_not_followed() {
        assert!(ours(std::process::id() as i32));
        assert!(!ours(1));
    }

    #[test]
    fn budget_drops_bursts() {
        let t = Instant::now();
        let mut b = Budget { since: t, used: 0, dropped: 0 };
        assert_eq!((0..BUDGET + 10).filter(|_| b.take(t)).count(), BUDGET);
        assert_eq!(b.dropped, 10);
        assert!(b.take(t + BUDGET_WINDOW));
    }
}