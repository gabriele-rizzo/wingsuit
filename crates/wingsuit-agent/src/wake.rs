//! "Hey Wingsuit" / "Wingsuit": spotting the wake phrase in a transcript.
//!
//! Runs on the on-device transcript (partials included, so the glow can start
//! while the user is still talking). Matching is fuzzy and phonetic because
//! speech recognition hears a made-up word in many ways: "wing suit",
//! "wingsuits", "winksuit", "Wing Sweet", "wings suit"... and, from Apple's
//! recognizer, "Where are you", "Wear your suit", "Hey, when is".
//!
//! Where it counts:
//! - "Wingsuit" alone: at the start of the utterance (after "um", "so"...) or
//!   of a sentence in it ("Okay. Wingsuit, open Safari").
//! - After a greeting ("Hey", "OK", "Ehi", and what "Hey" is misheard as:
//!   "Play", "A", "E"): anywhere in the first few words ("can you open Hey
//!   Wingsuit").
//! - The recognizer's whole-phrase mishearings ("Hey, where is", "Where are
//!   you"): only at the start of the utterance and only where an ordinary
//!   sentence wouldn't start that way.
//!
//! Ordinary words ("wing", "suit", "swing", "swimsuit", "wingspan") never wake it.

/// "Hey" and what it's transcribed as ("A", "Ah", "Eh", "Hay", "E"... and by
/// Apple's recognizer "Play").
const GREETINGS: &[&str] = &[
    "hey", "hi", "ok", "okay", "ehi", "ei", "hei", "hello", "yo", "ciao", "a", "ah", "eh", "e", "hay", "ay", "hej", "play", "pay", "oi", "ehy",
];
/// Skipped before the wake word at the start of an utterance ("Um, Wingsuit").
const FILLERS: &[&str] = &["um", "umm", "uh", "uhm", "er", "erm", "ehm", "so", "oh", "well", "and", "allora", "dai"];
/// Look for the phrase this far into an utterance (people start talking, then wake it).
const SEARCH_WORDS: usize = 8;
const WAKE: &str = "wingsuit";
/// First half of a split "wing suit" ("wings suit", "win suit", "wind suit").
const WING: &[&str] = &["wing", "wings", "win", "wind", "winds", "wink", "winks", "ving", "weng", "wingh"];
/// Second half: "suit" and how it's heard ("Wing Sweet", "Wing Soot", "wing sit").
const SUIT: &[&str] = &["suit", "suits", "suite", "suites", "sweet", "sweets", "soot", "sute", "sit", "soup"];
/// What Apple's recognizer makes of the whole word ("Wingsuit, search for
/// flights" -> "Wear your suit search for flights"). Each counts at the very
/// start of an utterance.
const HEARD_AS: &[&[&str]] = &[&["wear", "your", "suit"], &["where", "your", "suit"], &["wear", "you", "suit"], &["where", "are", "you", "suit"]];
/// ...and these only right after "Hey" at the start ("Hey, where is?",
/// "Hey, when is the new tab"): alone they start ordinary questions.
const HEARD_AS_GREETED: &[&[&str]] = &[&["where", "are", "you"], &["where", "is"], &["when", "is"], &["where", "you"], &["wear", "you"]];

fn norm(w: &str) -> String {
    w.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase()
}

/// How sure a span of words is "wingsuit".
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    /// Only after a greeting ("Hey Ringsuit", "Hey wing soot").
    Loose,
    /// The word itself, however it's spelled ("wing suit", "Wing Sweet", "windsuit").
    Strong,
}

/// "suitsweet" -> "suit"-style endings folded, so "wingsweet" is "wingsuit".
fn fold_suit(w: &str) -> String {
    for (from, to) in [("sweets", "suit"), ("sweet", "suit"), ("suites", "suit"), ("suite", "suit"), ("suits", "suit"), ("soot", "suit")] {
        if let Some(stem) = w.strip_suffix(from) {
            return format!("{stem}{to}");
        }
    }
    w.to_string()
}

/// If words[j..] start with something heard as "wingsuit": how many words it
/// took and how sure.
fn wingsuit_at(words: &[String], j: usize) -> Option<(usize, Match)> {
    let w = words.get(j)?;
    // One word: "Wingsuit", "wingsuits", "windsuit", "winsuit", "wing-suit", "wingsweet".
    let one = fold_suit(w);
    if one.len() >= 6 && one.starts_with('w') && wingsuit_core::fuzzy::edits_within(&one, WAKE, 1).is_some() {
        return Some((1, Match::Strong));
    }
    if one.len() >= 7 && one.starts_with("win") && wingsuit_core::fuzzy::edits_within(&one, WAKE, 2).is_some() {
        return Some((1, Match::Strong));
    }
    // Two words: "wing suit", "Wing Sweet", "wings suit", "win suit".
    if let Some(next) = words.get(j + 1) {
        if WING.contains(&w.as_str()) && SUIT.contains(&next.as_str()) {
            return Some((2, Match::Strong));
        }
        // Otherwise close in spelling, the second word sounding like "suit"
        // ("wing it", "wing sit" aside).
        let joined = fold_suit(&format!("{w}{next}"));
        if joined.len() >= 7 && wingsuit_core::fuzzy::edits_within(&joined, WAKE, 2).is_some() {
            let suit = next.starts_with('s') || next.starts_with('z');
            return Some((2, if joined.starts_with("win") && suit { Match::Strong } else { Match::Loose }));
        }
    }
    if one.len() >= 6 && wingsuit_core::fuzzy::edits_within(&one, WAKE, 2).is_some() {
        return Some((1, Match::Loose));
    }
    None
}

/// If words[j..] start with one of these phrases, its length.
fn phrase_at(words: &[String], j: usize, phrases: &[&[&str]]) -> Option<usize> {
    phrases.iter().find(|p| words.len() >= j + p.len() && p.iter().zip(&words[j..]).all(|(a, b)| a == b)).map(|p| p.len())
}

/// If `text` has the wake phrase near its start, the rest of it (original
/// casing, leading punctuation removed; empty if the user only said the phrase).
pub fn strip_wake(text: &str) -> Option<String> {
    let raw: Vec<&str> = text.split_whitespace().collect();
    let words: Vec<String> = raw.iter().map(|w| norm(w)).collect();
    // The last place the phrase starts within the first few words wins:
    // "can you place another num hey Wingsuit, can you place…" -> "can you place…".
    let mut found = None;
    for start in 0..words.len().min(SEARCH_WORDS) {
        if let Some(after) = wake_at(&raw, &words, start) {
            found = Some(after);
        }
    }
    found.map(|i| raw[i..].join(" ").trim_start_matches(|c: char| !c.is_alphanumeric()).trim().to_string())
}

/// If the wake phrase starts at word `i`, the index of the first word after it.
fn wake_at(raw: &[&str], words: &[String], i: usize) -> Option<usize> {
    // The start of the utterance, of a sentence in it, or after "um", "so"...
    let sentence_start = |k: usize| k == 0 || raw[k - 1].ends_with(['.', '?', '!']);
    let mut at_start = sentence_start(i);
    let mut j = i;
    if at_start {
        while j < words.len() && FILLERS.contains(&words[j].as_str()) {
            j += 1;
        }
    } else if !GREETINGS.contains(&words[j].as_str()) {
        return None;
    }
    let greeted = j < words.len() && GREETINGS.contains(&words[j].as_str());
    if greeted {
        j += 1;
    }
    // ("Hey wing" is a partial on its way to "Hey Wingsuit", not a wake.)
    if let Some((n, sure)) = wingsuit_at(words, j)
        && (sure == Match::Strong || greeted)
        // A bare "wingsuit" at a sentence start; mid-sentence only after a greeting.
        && (greeted || at_start)
    {
        return Some(j + n);
    }
    // The recognizer's whole-phrase mishearings: first thing said only.
    at_start &= i == 0;
    if at_start {
        if !greeted && let Some(n) = phrase_at(words, j, HEARD_AS) {
            return Some(j + n);
        }
        if greeted && matches!(words[j - 1].as_str(), "hey" | "hay" | "play" | "a" | "hi") && let Some(n) = phrase_at(words, j, HEARD_AS_GREETED) {
            return Some(j + n);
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
        // Apple's on-device recognizer (en-US) on synthetic "Hey Wingsuit, scroll down.":
        assert_eq!(strip_wake("Play Wingsuit scroll down").as_deref(), Some("scroll down"));
        assert!(only_wake("A windsuit."));
        assert!(!only_wake("Hey Wingsuit, open settings"));
    }

    #[test]
    fn the_word_alone_wakes_it() {
        assert_eq!(strip_wake("Wingsuit").as_deref(), Some(""));
        assert_eq!(strip_wake("Wingsuit.").as_deref(), Some(""));
        assert!(only_wake("Wingsuit?"));
        assert_eq!(strip_wake("Wingsuit, open Safari.").as_deref(), Some("open Safari."));
        assert_eq!(strip_wake("Wingsuit open Chrome").as_deref(), Some("open Chrome"));
        assert_eq!(strip_wake("Um, Wingsuit, open the downloads folder.").as_deref(), Some("open the downloads folder."));
        assert_eq!(strip_wake("So Wingsuit what time is it?").as_deref(), Some("what time is it?"));
        // At the start of a sentence within the utterance.
        assert_eq!(strip_wake("Okay. Wingsuit, open Mail.").as_deref(), Some("open Mail."));
        // Spelled every way it's heard.
        for heard in ["wing suit", "Wing-suit", "wingsuits", "Wing Sweet", "wingsweet", "winsuit", "Win suit", "Wings suit", "windsuit", "Wind suit", "Wing suite", "Wing soot", "Wingsuite"] {
            assert_eq!(strip_wake(&format!("{heard}, open Safari")).as_deref(), Some("open Safari"), "{heard}");
            assert!(only_wake(heard), "{heard}");
        }
        // Italian: "Wingsuit, apri Safari" (it-IT recognizer).
        assert_eq!(strip_wake("Wing Sweet, apri Safari").as_deref(), Some("apri Safari"));
    }

    #[test]
    fn what_apples_recognizer_hears() {
        // Real transcripts (user sessions and synthetic voices).
        assert_eq!(strip_wake("Play Wingsuit").as_deref(), Some(""));
        assert_eq!(strip_wake("A Wingsuit can you move upon the G6").as_deref(), Some("can you move upon the G6"));
        assert_eq!(strip_wake("E Wingsuit, open Safari").as_deref(), Some("open Safari"));
        assert_eq!(strip_wake("Hey, Wingsuit open the settings").as_deref(), Some("open the settings"));
        assert_eq!(strip_wake("Hey, where are you").as_deref(), Some(""));
        assert_eq!(strip_wake("Hey, where are you? Open Safari.").as_deref(), Some("Open Safari."));
        assert_eq!(strip_wake("Hey, when is the new tab?").as_deref(), Some("the new tab?"));
        assert_eq!(strip_wake("Hey, where is?").as_deref(), Some(""));
        // (Also heard: "Where are you search for flights". Without "Hey" that
        // is too close to an ordinary question to count.)
        assert!(strip_wake("Where are you search for flights").is_none());
        assert_eq!(strip_wake("Wear your suit search for flights").as_deref(), Some("search for flights"));
        // "Hey Wingsuit" mid-sentence (the recognizer put it after the start).
        assert_eq!(strip_wake("Can you open Hey Wingsuit?").as_deref(), Some(""));
        assert_eq!(strip_wake("Take the bishop with the phone Hey Wingsuit").as_deref(), Some(""));
        assert_eq!(strip_wake("Can you open Hey Wingsuit, open Safari").as_deref(), Some("open Safari"));
    }

    #[test]
    fn ignores_everything_else() {
        assert!(strip_wake("hey what's up").is_none());
        assert!(strip_wake("Hey, what's up?").is_none());
        assert!(strip_wake("I went wingsuit flying").is_none());
        assert!(strip_wake("I love Wingsuit flying videos").is_none());
        assert!(strip_wake("Can you search for Wingsuit?").is_none());
        assert!(strip_wake("hey wing").is_none());
        assert!(strip_wake("").is_none());
        for t in [
            "Wing",
            "Wing it",
            "Suit yourself",
            "Swing the door open",
            "This suit has wings",
            "The wings suit you",
            "Swimsuit season is here",
            "Swims in season is here",
            "Wingspan is long",
            "Winter is coming soon",
            "Open the settings",
            "Where is the file?",
            "Where are you going?",
            "When is the meeting?",
            "Can you tell me where are you from",
            "So when is it",
            "A wing",
            "Waiters open mind",
        ] {
            assert!(strip_wake(t).is_none(), "{t}");
        }
    }
}
