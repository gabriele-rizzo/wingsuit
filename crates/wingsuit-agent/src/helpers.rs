//! Window and snapshot helpers shared by the CLI and the app.

use std::time::Instant;

use anyhow::Result;
use wingsuit_windows::Backend;

use crate::config::Target;

/// The target window: a title match, else the foreground window (after an
/// optional delay to let the user switch to it).
pub fn pick_window(backend: &Backend, target: &Target) -> Result<uiautomation::UIElement> {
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
        None => backend.foreground_window(),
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
    norm(&n.name).contains(needle) || n.children.iter().any(|c| tree_contains(c, needle))
}

/// Check that `expect` became visible after the last action. Live UI events
/// usually prove it within ~10-20 ms; a fresh snapshot is the fallback.
/// Text that was already on screen before acting only counts if an event
/// shows it (re)appearing.
pub fn verify(
    expect: &str,
    before: &wingsuit_core::Snapshot,
    watcher: Option<&wingsuit_windows::events::Watcher>,
    backend: &Backend,
    window: &uiautomation::UIElement,
    since: Instant,
) -> Option<String> {
    let needle = norm(expect);
    if needle.is_empty() {
        return None;
    }
    let already = tree_contains(&before.root, &needle);
    let deadline = since + std::time::Duration::from_millis(1500);
    let mut next_snapshot = Instant::now() + std::time::Duration::from_millis(250);
    loop {
        if let Some(w) = watcher {
            while let Ok(ev) = w.rx.try_recv() {
                if ev.at >= since && norm(&ev.text).contains(&needle) {
                    return Some(format!("from a UI event ({})", ev.text));
                }
            }
        }
        let now = Instant::now();
        if !already && (now >= next_snapshot || watcher.is_none() || now >= deadline) {
            let target = backend.foreground_window().ok().filter(|fg| backend.same_process(fg, window)).unwrap_or_else(|| window.clone());
            if let Ok(s) = backend.snapshot(&target)
                && tree_contains(&s.snapshot.root, &needle)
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
