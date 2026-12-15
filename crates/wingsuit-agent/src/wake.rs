//! "Hey Wingsuit": spotting the wake phrase in a transcript.
//!
//! Runs on the on-device transcript (partials included, so the glow can start
//! while the user is still talking). Matching is fuzzy because speech
//! recognition hears a made-up word in many ways: "wing suit", "wingsuits",
//! "winksuit"...

/// "Hey" is often transcribed as "A", "Ah", "Eh", "Hay"...
const GREETINGS: &[&str] = &["hey", "hi", "ok", "okay", "ehi", "ei", "hei", "hello", "yo", "ciao", "a", "ah", "eh", "hay", "ay", "hej"];
/// Look for the phrase this far into an utterance (people start talking, then wake it).
const SEARCH_WORDS: usize = 8;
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
    // The last place the phrase starts within the first few words wins:
    // "can you place another num hey Wingsuit, can you place…" -> "can you place…".
    let mut found = None;
    for start in 0..words.len().min(SEARCH_WORDS) {
        if let Some(after) = wake_at(&words, start) {
            found = Some(after);
        }
    }
    found.map(|i| words[i..].join(" ").trim_start_matches(|c: char| !c.is_alphanumeric()).trim().to_string())
}

/// If the wake phrase starts at word `i`, the index of the first word after it.
fn wake_at(words: &[&str], i: usize) -> Option<usize> {
    let mut j = i;
    let greeted = j < words.len() && GREETINGS.contains(&norm(words[j]).as_str());
    if greeted {
        j += 1;
    }
    for take in [1usize, 2] {
        if j + take > words.len() {
            break;
        }
        let joined: String = words[j..j + take].iter().map(|w| norm(w)).collect();
        // Without a greeting, require the word to start like "wingsuit" (avoid
        // matching ordinary words mid-sentence).
        if joined.len() >= 6 && edit_distance(&joined, WAKE) <= 2 && (greeted || joined.starts_with("win")) {
            // A bare mid-sentence match only counts at the start or after a greeting.
            if !greeted && i > 0 {
                return None;
            }
            return Some(j + take);
        }
    }
    None
}

/// True if the utterance is nothing but the wake phrase (and fillers).
pub fn only_wake(text: &str) -> bool {
    strip_wake(text).is_some_and(|rest| rest.split_whitespace().all(|w| matches!(norm(w).as_str(), "" | "please" | "um" | "uh" | "eh")))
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
        // Seen in the field:
        assert_eq!(strip_wake("A windsuit.").as_deref(), Some(""));
        assert_eq!(
            strip_wake("can you place another num hey Wingsuit, can you place another number?").as_deref(),
            Some("can you place another number?")
        );
        assert!(only_wake("A windsuit."));
        assert!(!only_wake("Hey Wingsuit, open settings"));
    }

    #[test]
    fn ignores_everything_else() {
        assert!(strip_wake("hey what's up").is_none());
        assert!(strip_wake("I went wingsuit flying").is_none());
        assert!(strip_wake("hey wing").is_none());
        assert!(strip_wake("").is_none());
    }
}
