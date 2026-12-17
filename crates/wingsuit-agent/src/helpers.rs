//! Window and snapshot helpers shared by the CLI and the app.

use std::time::Instant;

use anyhow::Result;
use crate::platform::Backend;

use crate::config::Target;

/// The target window: a title match, else the foreground window (after an
/// optional delay to let the user switch to it).
pub fn pick_window(backend: &Backend, target: &Target) -> Result<crate::platform::Window> {
    if target.delay > 0 {
        eprintln!("Switch to the target window — using the foreground window in {}s…", target.delay);
        std::thread::sleep(std::time::Duration::from_secs(target.delay));
    }
    match &target.window {
        Some(title) => {
            let w = backend.find_window(title)?;
            backend.activate(&w)?;
            Ok(w)
        }
        None => backend.target_window(),
    }
}

/// The window to read for `window`'s app: its foreground window if that's the
/// same app (a dialog or new window it opened), else `window` itself.
pub fn front_of_app(backend: &Backend, window: &crate::platform::Window) -> crate::platform::Window {
    backend.foreground_window().ok().filter(|fg| backend.same_process(fg, window)).unwrap_or_else(|| window.clone())
}

/// What the user hears when an action would quit Wingsuit itself.
pub const CANT_QUIT_MYSELF: &str = if cfg!(target_os = "macos") {
    "I can't quit Wingsuit myself: use Quit in its menu bar menu."
} else {
    "I can't quit Wingsuit myself: right-click its tray icon and choose Quit."
};

/// What the model is told when its action was refused.
pub const REFUSED_SELF: &str = "REFUSED: that would quit Wingsuit, which is you. Wingsuit's own processes are never ended, with or without the user's OK: don't try another way; finish with done.";

/// Whether `action` would end Wingsuit's own processes: quit its window,
/// force-quit it in Activity Monitor / Task Manager, or kill it from a
/// terminal. `id` is the resolved target; pixel clicks are checked against
/// the element under the point. Normal actions cost nothing here: the app
/// name and the selection are read only for quit-like actions.
pub fn ends_wingsuit(backend: &Backend, snap: &crate::platform::WindowSnapshot, action: &wingsuit_core::Action, id: Option<usize>, frame: Option<&wingsuit_core::vision::Frame>) -> bool {
    use wingsuit_core::safety::{SelfRisk, confirmation_names_wingsuit, is_process_manager, names_wingsuit, self_risk};
    let target = id.and_then(|i| snap.snapshot.find(i)).or_else(|| match (action, frame) {
        (wingsuit_core::Action::ClickAt(x, y) | wingsuit_core::Action::DoubleClickAt(x, y), Some(f)) => snap.snapshot.node_at(f.to_screen(*x, *y)),
        _ => None,
    });
    match self_risk(action, target, &snap.snapshot.root) {
        None => false,
        Some(SelfRisk::Always) => true,
        Some(SelfRisk::Quits) => {
            let app = backend.app_name(snap);
            names_wingsuit(&app)
                || confirmation_names_wingsuit(&snap.snapshot.root)
                || is_process_manager(&app, &snap.snapshot.window_title) && backend.selected_items(snap).iter().any(|s| names_wingsuit(s))
        }
    }
}

pub fn norm(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .trim_matches(|c: char| c == '"' || c == '\'' || c == '.' || c == ':')
        .to_string()
}

pub fn tree_contains(n: &wingsuit_core::UiNode, needle: &str) -> bool {
    norm(&n.name).contains(needle) || (!n.secret && norm(&n.value).contains(needle)) || n.children.iter().any(|c| tree_contains(c, needle))
}

/// Menu and list options: the text showing up there is an option to pick, not
/// a result ("expect Standard" was "verified" by the navigation menu opening
/// on its "Standard Calculator" entry).
fn is_option(role: &str) -> bool {
    matches!(role, "MenuItem" | "ListItem")
}

/// [`tree_contains`] without menu and list options.
fn proof_in(n: &wingsuit_core::UiNode, needle: &str) -> bool {
    !is_option(&n.role) && (norm(&n.name).contains(needle) || (!n.secret && norm(&n.value).contains(needle)) || n.children.iter().any(|c| proof_in(c, needle)))
}

/// Whether `text` is on screen now in the window (or its app's window in
/// front): a title, element or field value, menu and list options aside.
/// For checking a done summary's claims.
pub fn on_screen(text: &str, backend: &Backend, window: &crate::platform::Window) -> bool {
    let needle = norm(text);
    if needle.is_empty() {
        return true;
    }
    let target = front_of_app(backend, window);
    let Ok(s) = backend.snapshot(&target) else { return true };
    if norm(&s.snapshot.window_title).contains(&needle) || proof_in(&s.snapshot.root, &needle) {
        return true;
    }
    // Field text isn't all in the snapshot (only the focused field's).
    let mut stack = vec![&s.snapshot.root];
    while let Some(n) = stack.pop() {
        stack.extend(n.children.iter());
        if n.editable && !n.secret && backend.element_value(&s, n.id).is_some_and(|v| norm(&v).contains(&needle)) {
            return true;
        }
    }
    false
}

/// Check that `expect` became visible after the last action. Live UI events
/// usually prove it within ~10-20 ms; a fresh snapshot is the fallback.
/// Text that was already on screen before acting only counts if an event
/// shows it (re)appearing.
pub fn verify(
    expect: &str,
    before: &wingsuit_core::Snapshot,
    watcher: Option<&crate::platform::events::Watcher>,
    backend: &Backend,
    window: &crate::platform::Window,
    since: Instant,
) -> Option<String> {
    let needle = norm(expect);
    if needle.is_empty() {
        return None;
    }
    let already = proof_in(&before.root, &needle);
    let deadline = since + std::time::Duration::from_millis(1500);
    let mut next_snapshot = Instant::now() + std::time::Duration::from_millis(250);
    loop {
        if let Some(w) = watcher {
            while let Ok(ev) = w.rx.try_recv() {
                // Text that was already there only counts if it (re)appears:
                // a state change on it says nothing ("Create account" turning
                // enabled once the terms were ticked ended a sign-up early).
                if already && is_state_event(&ev.text) {
                    continue;
                }
                if ev.at >= since && !ev.text.contains("MenuItem \"") && !ev.text.contains("ListItem \"") && norm(&ev.text).contains(&needle) {
                    return Some(format!("from a UI event ({})", ev.text));
                }
            }
        }
        let now = Instant::now();
        if !already && (now >= next_snapshot || watcher.is_none() || now >= deadline) {
            let target = front_of_app(backend, window);
            if let Ok(s) = backend.snapshot(&target)
                && proof_in(&s.snapshot.root, &needle)
            {
                return Some("in a fresh snapshot".to_string());
            }
            next_snapshot = now + std::time::Duration::from_millis(250);
        }
        if now >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// An event line about an element's state, not its text appearing:
/// "enabled = true Button "Create account"", "focus -> ...", "toggle = ...",
/// "menu closed: ..." (macOS).
pub fn is_state_event(line: &str) -> bool {
    ["enabled =", "toggle =", "selected =", "expanded state =", "focus ->", "menu closed:"].iter().any(|p| line.starts_with(p))
}

pub fn focused_rect(n: &wingsuit_core::UiNode) -> Option<wingsuit_core::Rect> {
    if n.focused && !n.rect.is_empty() && n.children.is_empty() {
        return Some(n.rect);
    }
    n.children.iter().find_map(focused_rect)
}

pub fn short(s: &str, n: usize) -> String {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    if s.chars().count() > n { s.chars().take(n - 1).collect::<String>() + "…" } else { s }
}

#[allow(dead_code)]
fn _instant(_: Instant) {}

/// "open chrome", "launch spotify", "apri calcolatrice": the app name, if the
/// whole utterance is just a request to open an app.
pub fn app_launch_target(text: &str) -> Option<String> {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let fillers = ["can", "you", "could", "would", "please", "hey", "ok", "okay", "just", "puoi", "potresti", "per", "favore", "mi", "for", "me"];
    let mut i = 0;
    while i < words.len() && fillers.contains(&words[i].as_str()) {
        i += 1;
    }
    let verbs = ["open", "launch", "start", "run", "apri", "avvia", "lancia", "esegui"];
    if i >= words.len() || !verbs.contains(&words[i].as_str()) {
        return None;
    }
    i += 1;
    let articles = ["the", "a", "an", "app", "il", "lo", "la", "l", "un", "una", "l'app", "app"];
    while i < words.len() && articles.contains(&words[i].as_str()) {
        i += 1;
    }
    let mut rest: Vec<&str> = words[i..].iter().map(String::as_str).collect();
    while rest.last().is_some_and(|w| fillers.contains(w) || *w == "app") {
        rest.pop();
    }
    // Only a plain name: anything more ("a new chrome tab", "chrome and…") is for the model.
    let stop = ["and", "then", "e", "poi", "new", "nuova", "nuovo", "tab", "scheda", "in", "with", "con", "on", "su"];
    if rest.is_empty() || rest.len() > 3 || rest.iter().any(|w| stop.contains(w)) {
        return None;
    }
    Some(rest.join(" "))
}

/// Words from the instruction that could name an app ("chrome", "whatsapp").
fn app_words(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "open", "close", "new", "tab", "tabs", "window", "page", "file", "click", "press", "type", "the", "and", "with", "for", "this",
        "that", "please", "could", "would", "can", "you", "into", "from", "then", "there", "here", "what", "make", "show", "find",
        "message", "chat", "first", "last", "next", "apri", "chiudi", "nuova", "nuovo", "scheda", "finestra", "pagina", "questo",
        "questa", "poi", "dove", "cosa", "mostra", "trova",
    ];
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| w.len() >= 4 && !STOP.contains(&w.as_str()))
        .collect()
}

/// If the instruction names an app that isn't the current window but is open
/// (e.g. "open a new Chrome tab" while OpenCode is in front), that window.
pub fn mentioned_window(text: &str, current_title: &str, windows: &[(String, crate::platform::Window)]) -> Option<crate::platform::Window> {
    let words = other_app_words(text, current_title)?;
    let me = std::process::id();
    windows
        .iter()
        .find(|(title, el)| el.get_process_id().unwrap_or(me) != me && title_has_word(title, &words))
        .map(|(_, el)| el.clone())
}

/// Whether [`mentioned_window`] could find a window among these titles:
/// checked on the cheap title list first, so the windows (one UI Automation
/// call each) are only read when switching is likely.
pub fn mentions_window_title(text: &str, current_title: &str, titles: &[String]) -> bool {
    other_app_words(text, current_title).is_some_and(|words| titles.iter().any(|t| title_has_word(t, &words)))
}

/// The instruction's app words, or `None` if the current window already is
/// the app the user means.
fn other_app_words(text: &str, current_title: &str) -> Option<Vec<String>> {
    let current = current_title.to_lowercase();
    let words = app_words(text);
    (!words.iter().any(|w| current.contains(w.as_str()))).then_some(words)
}

fn title_has_word(title: &str, words: &[String]) -> bool {
    let t = title.to_lowercase();
    let title_words: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).collect();
    words.iter().any(|w| title_words.contains(&w.as_str()))
}

/// What the speech recognizer should expect now: sites in Wingsuit's
/// memory, open window titles, popular web apps, installed apps (see
/// [`crate::vocab`]). Tens of ms (window titles); run it off the voice path.
pub fn vocabulary(backend: Option<&Backend>) -> Vec<String> {
    let titles = backend.map(|b| b.window_titles()).unwrap_or_default();
    let apps: Vec<String> = crate::platform::apps::list().into_iter().map(|a| a.name).collect();
    let keys = crate::vocab::memory_keys(crate::memory::Memory::default().dir());
    crate::vocab::build(&keys, &titles, &apps)
}

#[cfg(test)]
mod tests {
    use super::app_launch_target as t;

    #[test]
    fn state_events_are_not_appearances() {
        assert!(super::is_state_event("enabled = true Button \"Create account\""));
        assert!(super::is_state_event("focus -> Edit \"Search\""));
        assert!(!super::is_state_event("changed Text \"Display is 56\""));
        assert!(!super::is_state_event("appeared in Text \"Account created\""));
        assert!(super::is_state_event("menu closed: Menu \"File\""));
    }

    #[test]
    fn mentioned_titles_without_reading_windows() {
        let titles = vec!["New Tab - Google Chrome".to_string(), "Calculator".to_string()];
        assert!(super::mentions_window_title("open a new Chrome tab", "Notepad", &titles));
        // Already in Chrome: nothing to switch to.
        assert!(!super::mentions_window_title("open a new Chrome tab", "Inbox - Google Chrome", &titles));
        assert!(!super::mentions_window_title("open a new Firefox tab", "Notepad", &titles));
    }

    #[test]
    fn app_words_skip_generic_ones() {
        assert_eq!(super::app_words("can you open a new Chrome tab?"), vec!["chrome"]);
        assert_eq!(super::app_words("apri la chat su WhatsApp"), vec!["whatsapp"]);
    }

    #[test]
    fn app_launch_phrases() {
        assert_eq!(t("Open Chrome.").as_deref(), Some("chrome"));
        assert_eq!(t("can you open the calculator please").as_deref(), Some("calculator"));
        assert_eq!(t("apri la calcolatrice").as_deref(), Some("calcolatrice"));
        assert_eq!(t("launch Visual Studio Code").as_deref(), Some("visual studio code"));
        assert!(t("can you open a new Chrome tab?").is_none());
        assert!(t("open chrome and go to youtube").is_none());
        assert!(t("click open").is_none());
    }
}
