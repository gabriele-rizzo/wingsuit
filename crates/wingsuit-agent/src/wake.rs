//! "Hey Wingsuit": spotting the wake phrase in a transcript.
//!
//! Runs on the on-device transcript (partials included, so the glow can start
//! while the user is still talking). Matching is fuzzy because speech
//! recognition hears a made-up word in many ways: "wing suit", "wingsuits",
//! "winksuit"...

const GREETINGS: &[&str] = &["hey", "hi", "ok", "okay", "ehi", "ei", "hei", "hello", "yo", "ciao"];
const WAKE: &str = "wingsuit";

fn norm(w: &str) -> String {
    w.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != *cb)).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// If `text` starts with the wake phrase, the rest of it (original casing,
/// leading punctuation removed; empty if the user only said the phrase).
pub fn strip_wake(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return None;
    }
    let mut i = 0;
    if GREETINGS.contains(&norm(words[0]).as_str()) {
        i = 1;
    }
    // The wake word may be heard as one or two words ("wing suit").
    for take in [1usize, 2] {
        if i + take > words.len() {
            break;
        }
        let joined: String = words[i..i + take].iter().map(|w| norm(w)).collect();
        if joined.len() >= 6 && edit_distance(&joined, WAKE) <= 2 && (i == 1 || joined.starts_with('w')) {
            let rest = words[i + take..].join(" ");
            return Some(rest.trim_start_matches(|c: char| !c.is_alphanumeric()).trim().to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spots_the_wake_phrase() {
        assert_eq!(strip_wake("Hey Wingsuit, open settings.").as_deref(), Some("open settings."));
        assert_eq!(strip_wake("hey wing suit open settings").as_deref(), Some("open settings"));
        assert_eq!(strip_wake("Hey wingsuits, what's up").as_deref(), Some("what's up"));
        assert_eq!(strip_wake("Hey winksuit.").as_deref(), Some(""));
        assert_eq!(strip_wake("Ehi Wingsuit, apri le impostazioni").as_deref(), Some("apri le impostazioni"));
        assert_eq!(strip_wake("Wingsuit, close the calculator").as_deref(), Some("close the calculator"));
        // Exactly what Parakeet transcribed from synthetic speech:
        assert_eq!(strip_wake("Hey Wing suit, open the settings.").as_deref(), Some("open the settings."));
        assert_eq!(strip_wake("Hey Wing Soot.").as_deref(), Some(""));
    }

    #[test]
    fn ignores_everything_else() {
        assert!(strip_wake("hey what's up").is_none());
        assert!(strip_wake("I went wingsuit flying").is_none());
        assert!(strip_wake("hey wing").is_none());
        assert!(strip_wake("").is_none());
    }
}
