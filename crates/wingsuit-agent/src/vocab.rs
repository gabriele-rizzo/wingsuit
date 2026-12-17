//! Names the speech recognizer should expect, from what's around: sites
//! Wingsuit has memory of, open window titles, popular web apps and
//! installed apps. Apple's recognizer turned "excalidraw.com" into
//! "kellydraw.com" and "Excalidraw" into nothing; given the name as a
//! contextual phrase it hears it. Platform-independent: the caller collects
//! the titles and app names.

/// Most phrases (the recognizer adds the wake phrase; Apple recommends at
/// most 100 in all).
pub const MAX: usize = 96;

/// Well-known web apps and sites whose names a recognizer doesn't know.
/// Short and fixed: each entry costs a slot.
pub const POPULAR: &[&str] = &[
    "Excalidraw", "excalidraw.com", "tldraw", "Figma", "Canva", "Miro", "Notion", "Obsidian", "GitHub", "github.com", "GitLab", "YouTube",
    "Gmail", "Google Docs", "Google Sheets", "Google Slides", "Google Drive", "Google Maps", "Google Calendar", "Search Console", "ChatGPT",
    "Claude", "Perplexity", "Wikipedia", "Reddit", "LinkedIn", "Spotify", "Netflix", "WhatsApp", "Telegram", "Slack", "Discord", "Trello",
    "Jira", "Linear", "Vercel", "Stack Overflow", "Hacker News", "Amazon", "eBay", "Airbnb", "Booking.com", "Duolingo", "Sudoku",
];

/// The names in a memory file name ("helium - excalidraw.com" ->
/// "excalidraw.com", "Excalidraw"; "calculator" -> "calculator").
pub fn from_memory_key(key: &str) -> Vec<String> {
    let place = key.rsplit_once(" - ").map(|(_, p)| p).unwrap_or(key).trim();
    let mut out = Vec::new();
    if place.is_empty() || matches!(place, "new tab" | "untitled") {
        return out;
    }
    if let Some((name, _tld)) = place.strip_prefix("www.").unwrap_or(place).split_once('.')
        && !name.is_empty()
        && !place.contains(' ')
    {
        out.push(place.to_string());
        out.push(capitalise(name));
    } else {
        out.push(place.to_string());
    }
    out
}

/// The names in a window title: its parts ("Excalidraw Whiteboard - Helium"
/// -> "Excalidraw Whiteboard", "Helium"), short ones only.
pub fn from_title(title: &str) -> Vec<String> {
    const GENERIC: &[&str] = &["new tab", "untitled", "home", "settings", "nuova scheda", "senza titolo", "inbox"];
    title
        .split([' ', '\u{a0}'])
        .collect::<Vec<_>>()
        .join(" ")
        .split(" - ")
        .flat_map(|p| p.split(" — "))
        .flat_map(|p| p.split(" – "))
        .flat_map(|p| p.split(" | "))
        .flat_map(|p| p.split(" · "))
        .map(|p| p.trim().trim_matches(|c: char| !c.is_alphanumeric()).to_string())
        .filter(|p| (2..=32).contains(&p.chars().count()) && p.split_whitespace().count() <= 3 && !GENERIC.contains(&p.to_lowercase().as_str()))
        .filter(|p| p.chars().any(char::is_alphabetic))
        .collect()
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// The phrases, most specific first: sites Wingsuit worked in, what's open
/// now, popular web apps, installed apps; without repeats, at most [`MAX`].
pub fn build(memory_keys: &[String], titles: &[String], apps: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |w: String| {
        let w = w.trim().to_string();
        if out.len() < MAX && !w.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(&w)) {
            out.push(w);
        }
    };
    for k in memory_keys.iter().take(20) {
        for w in from_memory_key(k) {
            add(w);
        }
    }
    for t in titles.iter().take(15) {
        for w in from_title(t).into_iter().take(3) {
            add(w);
        }
    }
    for w in POPULAR {
        add(w.to_string());
    }
    for a in apps.iter().filter(|a| a.split_whitespace().count() <= 3 && a.chars().count() <= 32) {
        add(a.clone());
    }
    out
}

/// The memory folder's notes, as keys ("helium - excalidraw.com").
pub fn memory_keys(dir: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut keyed: Vec<(std::time::SystemTime, String)> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
        .filter_map(|e| {
            let when = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            Some((when, e.path().file_stem()?.to_string_lossy().to_string()))
        })
        .collect();
    // Most recently used first.
    keyed.sort_by_key(|k| std::cmp::Reverse(k.0));
    keyed.into_iter().map(|(_, k)| k).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_names_from_memory_files() {
        assert_eq!(from_memory_key("helium - excalidraw.com"), vec!["excalidraw.com", "Excalidraw"]);
        assert_eq!(from_memory_key("helium - new tab"), Vec::<String>::new());
        assert_eq!(from_memory_key("calculator"), vec!["calculator"]);
        assert_eq!(from_memory_key("safari - www.notion.so"), vec!["www.notion.so", "Notion"]);
    }

    #[test]
    fn names_from_window_titles() {
        assert_eq!(from_title("Excalidraw Whiteboard - Helium"), vec!["Excalidraw Whiteboard", "Helium"]);
        assert_eq!(from_title("New tab - Helium"), vec!["Helium"]);
        assert!(from_title("Re: the quarterly numbers we discussed on Monday - Gmail").contains(&"Gmail".to_string()));
        assert!(from_title("Re: the quarterly numbers we discussed on Monday - Gmail").len() == 1);
    }

    #[test]
    fn bounded_and_most_specific_first() {
        let apps: Vec<String> = (0..300).map(|i| format!("App {i}")).collect();
        let v = build(&["helium - excalidraw.com".into()], &["Figma Design - Figma".into()], &apps);
        assert_eq!(v.len(), MAX);
        assert_eq!(&v[..4], &["excalidraw.com", "Excalidraw", "Figma Design", "Figma"]);
        // Repeats are dropped (Excalidraw is also popular).
        assert_eq!(v.iter().filter(|w| w.eq_ignore_ascii_case("excalidraw")).count(), 1);
        assert!(v.contains(&"App 0".to_string()));
    }
}
