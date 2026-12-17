//! Installed apps, for "open <app>".

use std::path::PathBuf;

pub struct App {
    pub name: String,
    pub path: PathBuf,
}

fn dirs() -> Vec<PathBuf> {
    let mut d = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
        PathBuf::from("/System/Applications/Utilities"),
        PathBuf::from("/Applications/Utilities"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        d.push(PathBuf::from(home).join("Applications"));
    }
    d
}

/// Warm the app folders (a background thread at startup), so the first
/// "open <app>" is instant. Same name as on Windows.
pub fn refresh() {
    let _ = list();
}

/// Every .app in the usual folders.
pub fn list() -> Vec<App> {
    let mut out = Vec::new();
    for dir in dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "app")
                && let Some(stem) = p.file_stem()
            {
                out.push(App { name: stem.to_string_lossy().to_string(), path: p });
            }
        }
    }
    out
}

/// The app best matching `query`: exact name, then a name starting with it,
/// then one containing it (case-insensitive).
pub fn find(query: &str) -> Option<App> {
    let q = query.trim().trim_matches('"').to_lowercase();
    if q.is_empty() {
        return None;
    }
    let apps = list();
    let pos = |pred: &dyn Fn(&str) -> bool| apps.iter().position(|a| pred(&a.name.to_lowercase()));
    let i = pos(&|n| n == q).or_else(|| pos(&|n| n.starts_with(&q))).or_else(|| pos(&|n| q.len() >= 3 && n.contains(&q)))?;
    apps.into_iter().nth(i)
}