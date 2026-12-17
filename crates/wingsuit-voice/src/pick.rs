//! Several recognizers, one per language, heard the same utterance: which
//! transcript to keep, and whose partials to show meanwhile.
//! Platform-independent so it's tested everywhere.
//!
//! Measured on synthetic speech (`say`, 14 English and 17 Italian commands,
//! en-US and it-IT recognizers on the same audio): the recognizer for the
//! language actually spoken reports a far higher mean word confidence (right
//! one 0.26-0.99, median 0.93; wrong one 0.00-0.70, median 0.09). Confidence
//! alone picked the right language 31/31 times. Two signals guard the close
//! calls: a command verb of the recognizer's own language first ("apri",
//! "open"; a recognizer hearing a foreign language makes up its own words,
//! "Ari Demento" for "apri Rendimento") and the wake phrase.

use std::time::Duration;

/// One language's final transcript.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) struct Candidate {
    /// "it-IT".
    pub language: String,
    pub heard: Heard,
    /// When it came after the audio ended; `None`: not in time.
    pub arrived: Option<Duration>,
}

/// One recognised word (or a few, as the recognizer groups them).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Word {
    pub text: String,
    /// 0..1.
    pub confidence: f32,
    /// Start and length in the utterance, seconds.
    pub start: f64,
    pub duration: f64,
}

/// A transcript with per-word confidence.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Heard {
    pub text: String,
    pub words: Vec<Word>,
}

impl Heard {
    pub fn confidence(&self) -> f32 {
        if self.words.is_empty() { 0.0 } else { self.words.iter().map(|w| w.confidence).sum::<f32>() / self.words.len() as f32 }
    }
}

/// A final this sure is taken without waiting for the other languages (the
/// wrong language's best was 0.70).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const SURE: f32 = 0.85;
/// A command verb of the recognizer's own language first.
const VERB_BONUS: f32 = 0.15;
/// The wake phrase heard where the others didn't.
const WAKE_BONUS: f32 = 0.10;

/// How commands (and questions) start, per language.
fn verbs(language: &str) -> &'static [&'static str] {
    match language.split(['-', '_']).next().unwrap_or_default() {
        "en" => &[
            "open", "close", "quit", "search", "find", "go", "click", "tap", "press", "type", "write", "send", "reply", "turn", "switch",
            "scroll", "show", "hide", "play", "pause", "stop", "start", "make", "create", "new", "select", "copy", "paste", "cut", "save",
            "delete", "remove", "add", "set", "change", "move", "drag", "read", "take", "zoom", "mute", "unmute", "minimize", "maximize",
            "what", "what's", "how", "where", "when", "who", "why", "which", "can", "could", "please", "put", "fill", "check", "solve",
        ],
        "it" => &[
            "apri", "chiudi", "esci", "cerca", "trova", "vai", "clicca", "premi", "tocca", "scrivi", "digita", "manda", "invia", "rispondi",
            "attiva", "disattiva", "accendi", "spegni", "scorri", "mostra", "nascondi", "riproduci", "metti", "ferma", "avvia", "fai",
            "crea", "nuova", "nuovo", "seleziona", "copia", "incolla", "taglia", "salva", "elimina", "cancella", "togli", "aggiungi",
            "imposta", "cambia", "sposta", "leggi", "ingrandisci", "riduci", "torna", "ricarica", "aggiorna", "che", "cosa", "come", "dove",
            "quando", "chi", "perché", "quale", "quanto", "puoi", "per", "compila", "controlla", "risolvi",
        ],
        _ => &[],
    }
}

fn norm(w: &str) -> String {
    w.chars().filter(|c| c.is_alphanumeric() || *c == '\'').collect::<String>().to_lowercase()
}

/// What follows the wake phrase (or the whole text if there's none).
fn command_part(text: &str, wake: fn(&str) -> bool) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    match wake_words(&words, wake) {
        Some(k) => words[k..].join(" "),
        None => text.to_string(),
    }
}

/// How many words the wake phrase takes at the start of `words` (the
/// shortest start the check accepts).
fn wake_words(words: &[&str], wake: fn(&str) -> bool) -> Option<usize> {
    (1..=words.len().min(4)).find(|&k| wake(&words[..k].join(" ")))
}

/// Starts with a command verb of `language` (after the wake phrase).
fn starts_with_verb(text: &str, language: &str, wake: fn(&str) -> bool) -> bool {
    let rest = command_part(text, wake);
    rest.split_whitespace().next().is_some_and(|w| verbs(language).contains(&norm(w).as_str()))
}

/// A quick stand-in for the engine's wake-phrase check (used until it sets its own).
pub(crate) fn has_wake_word(text: &str) -> bool {
    text.split_whitespace().take(4).any(|w| norm(w).starts_with("wingsuit"))
}

pub(crate) fn score(c: &Candidate, wake: fn(&str) -> bool) -> f32 {
    if c.heard.text.trim().is_empty() {
        return 0.0;
    }
    let mut s = c.heard.confidence();
    if starts_with_verb(&c.heard.text, &c.language, wake) {
        s += VERB_BONUS;
    }
    if wake(&c.heard.text) {
        s += WAKE_BONUS;
    }
    s
}

/// The best candidate's index and its text. If another language heard the
/// wake phrase and the best didn't, the phrase is put in front of the best
/// text (in place of what it made of those first words), so saying
/// "Wingsuit" works whichever language wins.
pub(crate) fn best(candidates: &[Candidate], wake: fn(&str) -> bool) -> (usize, String) {
    let mut best = 0;
    for (i, c) in candidates.iter().enumerate() {
        if score(c, wake) > score(&candidates[best], wake) {
            best = i;
        }
    }
    let text = candidates[best].heard.text.clone();
    if text.trim().is_empty() || wake(&text) {
        return (best, text);
    }
    for c in candidates {
        if let Some(end) = wake_end(&c.heard, wake) {
            return (best, graft_wake(&candidates[best].heard, end));
        }
    }
    (best, text)
}

/// When the wake phrase at the start of `h` ends (seconds), if it has one.
fn wake_end(h: &Heard, wake: fn(&str) -> bool) -> Option<f64> {
    let texts: Vec<&str> = h.words.iter().map(|w| w.text.as_str()).collect();
    if texts.is_empty() {
        return None;
    }
    // Words as the recognizer grouped them; the check splits on spaces itself.
    (1..=texts.len().min(4)).find(|&k| wake(&texts[..k].join(" "))).map(|k| h.words[k - 1].start + h.words[k - 1].duration)
}

/// "Wingsuit, " and what `h` heard after `end` seconds.
fn graft_wake(h: &Heard, end: f64) -> String {
    // A word is part of the wake phrase if it starts before the phrase ends
    // (with a little slack: the two recognizers place words a bit differently).
    let rest: Vec<&str> = h.words.iter().filter(|w| w.start + 0.05 >= end).map(|w| w.text.as_str()).collect();
    let rest = rest.join(" ");
    let rest = rest.trim_start_matches(|c: char| !c.is_alphanumeric());
    if rest.is_empty() { "Wingsuit".into() } else { format!("Wingsuit, {rest}") }
}

/// Whose partial to show: `current` until another language's partial fits
/// clearly better (a command verb of its own language first, the wake
/// phrase). Changes rarely, so the caption doesn't flicker.
pub(crate) fn partial_leader(partials: &[(&str, &str)], current: usize, wake: fn(&str) -> bool) -> usize {
    let fit = |(language, text): (&str, &str)| -> u8 {
        if text.trim().is_empty() {
            return 0;
        }
        u8::from(starts_with_verb(text, language, wake)) + u8::from(wake(text))
    };
    let mine = partials.get(current).map(|p| fit(*p)).unwrap_or(0);
    let mut leader = current;
    let mut top = mine;
    for (i, p) in partials.iter().enumerate() {
        let f = fit(*p);
        if f > top {
            leader = i;
            top = f;
        }
    }
    leader
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard(words: &[(&str, f32)]) -> Heard {
        let text = words.iter().map(|w| w.0).collect::<Vec<_>>().join(" ");
        let words = words
            .iter()
            .enumerate()
            .map(|(i, (t, c))| Word { text: t.to_string(), confidence: *c, start: i as f64 * 0.4, duration: 0.35 })
            .collect();
        Heard { text, words }
    }

    fn cand(language: &str, words: &[(&str, f32)]) -> Candidate {
        Candidate { language: language.into(), heard: heard(words), arrived: Some(Duration::from_millis(40)) }
    }

    /// Measured with `WINGSUIT_SPEECH_DEBUG=1 wingsuit listen --file … --language en-US,it-IT`.
    #[test]
    fn picks_the_language_spoken() {
        let w = has_wake_word;
        // "Apri rendimento" (Italian voice).
        let c = [cand("en-US", &[("Happy Demento", 0.05)]), cand("it-IT", &[("Apri", 0.97), ("rendimento", 0.99)])];
        assert_eq!(best(&c, w), (1, "Apri rendimento".into()));
        // "Close the tab" (English voice): low confidence, still the right one.
        let c = [cand("en-US", &[("Close", 0.51), ("the", 0.80), ("tab", 0.52)]), cand("it-IT", &[("Ti", 0.34)])];
        assert_eq!(best(&c, w).0, 0);
        // "Open Safari": the Italian recognizer hears the same words, less sure.
        let c = [cand("en-US", &[("Open", 0.96), ("Safari", 0.98)]), cand("it-IT", &[("Open", 0.55), ("Safari", 0.73)])];
        assert_eq!(best(&c, w).0, 0);
        // "Wingsuit, apri Rendimento": close on confidence; the verb decides.
        let c = [
            cand("en-US", &[("Doing", 0.31), ("sweet", 0.67), ("Demento", 0.50)]),
            cand("it-IT", &[("Wing", 0.35), ("Sweet,", 0.32), ("apri", 0.76), ("rendimento", 0.91)]),
        ];
        assert_eq!(best(&c, w).0, 1);
        // An empty transcript never wins.
        let c = [cand("en-US", &[]), cand("it-IT", &[("Vai", 0.34), ("su.com", 0.18)])];
        assert_eq!(best(&c, w).0, 1);
        // Ties go to the main language.
        let c = [cand("en-US", &[("Safari", 0.7)]), cand("it-IT", &[("Safari", 0.7)])];
        assert_eq!(best(&c, w).0, 0);
    }

    #[test]
    fn verbs_count_only_in_their_own_language() {
        let w = has_wake_word;
        assert!(starts_with_verb("Apri Safari", "it-IT", w));
        assert!(!starts_with_verb("Open Safari", "it-IT", w));
        assert!(starts_with_verb("Wingsuit, open the settings", "en-US", w));
        assert!(!starts_with_verb("Ari Demento", "en-US", w));
    }

    #[test]
    fn keeps_the_wake_phrase_another_language_heard() {
        let w = has_wake_word;
        // English heard the wake word, Italian the command.
        let c = [
            cand("en-US", &[("Wingsuit", 0.6), ("a", 0.2), ("pre", 0.1), ("Demento", 0.1)]),
            cand("it-IT", &[("Ving", 0.5), ("su", 0.6), ("apri", 0.95), ("rendimento", 0.97)]),
        ];
        // The Italian words heard during "Wingsuit" (0..0.35 s) are replaced.
        assert_eq!(best(&c, w), (1, "Wingsuit, su apri rendimento".into()));
        // Nobody heard it: nothing added.
        let c = [cand("en-US", &[("Happy", 0.02)]), cand("it-IT", &[("Apri", 0.9), ("rendimento", 0.9)])];
        assert_eq!(best(&c, w).1, "Apri rendimento");
    }

    #[test]
    fn partial_leader_changes_only_for_a_better_fit() {
        let w = has_wake_word;
        // English leads by default; Italian takes over once it starts with "Apri".
        assert_eq!(partial_leader(&[("en-US", "Ari"), ("it-IT", "Apri")], 0, w), 1);
        // Both fit as well: no switch (no flicker).
        assert_eq!(partial_leader(&[("en-US", "Open"), ("it-IT", "Apri")], 0, w), 0);
        assert_eq!(partial_leader(&[("en-US", "Open"), ("it-IT", "Apri")], 1, w), 1);
        // The wake phrase counts.
        assert_eq!(partial_leader(&[("en-US", "Doing sweet"), ("it-IT", "Wingsuit apri")], 0, w), 1);
        assert_eq!(partial_leader(&[("en-US", ""), ("it-IT", "")], 0, w), 0);
    }
}
