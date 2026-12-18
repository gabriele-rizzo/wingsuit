//! Reflex layer: run simple spoken commands without a model.
//!
//! "click save", "premi uguale", "press 7", "scroll down", "torna indietro",
//! "type hello", "go to example.com" (browser address bar), "add 15 and 27"
//! (calculator buttons), "open the Downloads folder", "the search box",
//! "the second tab", "the checkbox next to Remember me", "turn on Wi-Fi",
//! "set the email to ada@example.com" are matched locally against the current
//! snapshot and turned into actions in well under a millisecond, with zero
//! tokens. It only fires when it is confident; anything else returns `None`
//! and goes to the model. A wrong click costs far more than a model call, so
//! every rule below errs towards `None`.
//!
//! Confidence rules:
//! - the whole utterance must fit a known pattern (no leftover words);
//! - an element is chosen by a score (exact name, another app's word for it,
//!   a translation, whole words, plurals, small speech-to-text slips): every
//!   spoken word must land on the element's name, the best score must pass
//!   [`ACT_MIN`] and beat every other element by [`MARGIN`]; a disabled or
//!   secret winner is refused, never swapped for the next best;
//! - ordinals ("the second tab") need an explicit role and elements on one
//!   row or one column; spatial phrases ("the button below Password") need a
//!   uniquely named anchor and a clear nearest element;
//! - toggles only fire when the element's on/off state is known;
//! - key commands only fire for a known key or shortcut phrase;
//! - several commands joined by "then" / "poi" / commas fire only if every
//!   part is confident.

use crate::action::{Action, Target};
use crate::ui::{Rect, Snapshot, UiNode};

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub actions: Vec<Action>,
    /// Human-readable summary, e.g. `click Button "Seven"`.
    pub summary: String,
}

/// The snapshot plus its element index, built on first use (typing, URLs and
/// calculations don't need it).
struct Ctx<'a> {
    snap: &'a Snapshot,
    index: std::cell::OnceCell<Index<'a>>,
}

impl<'a> Ctx<'a> {
    fn idx(&self) -> &Index<'a> {
        self.index.get_or_init(|| Index::new(self.snap))
    }
}

/// Plan an utterance against the snapshot, or `None` if it needs the model.
pub fn plan(utterance: &str, snap: &Snapshot) -> Option<Plan> {
    let cx = Ctx { snap, index: Default::default() };
    // Typing takes the rest of the utterance verbatim (casing, commas and all).
    if matches!(split_verb(&strip_fillers(utterance)), Some((Verb::Type, _))) {
        let (_, a, s) = plan_one(utterance, &cx, Verb::Type)?;
        return Some(Plan { actions: vec![a], summary: s });
    }
    // Whole-utterance patterns that need a particular screen: a browser's
    // address bar, a calculator's buttons.
    if let Some(p) = url_plan(utterance, snap).or_else(|| calc_plan(utterance, snap)).or_else(|| scroll_plan(utterance, snap)) {
        return Some(p);
    }
    let parts = split_commands(utterance);
    if let Some(p) = plan_parts(&parts, &cx) {
        return Some(p);
    }
    // "set the message to Hello, see you then": the text may hold commas or
    // "then", which split it into parts that don't stand alone.
    if parts.len() > 1
        && let Some((_, a, s)) = set_one(utterance, &cx)
    {
        return Some(Plan { actions: vec![a], summary: s });
    }
    None
}

/// "close the tab", "close this tab", "chiudi la scheda" (no tab named).
fn closes_tab(words: &[String]) -> bool {
    let [verb, rest @ ..] = words else { return false };
    if !matches!(verb.as_str(), "close" | "chiudi") {
        return false;
    }
    let rest: Vec<&str> = rest.iter().map(String::as_str).filter(|w| !ARTICLES.contains(w) && !matches!(*w, "this" | "that" | "current" | "questa" | "quella" | "corrente" | "attuale")).collect();
    matches!(rest.as_slice(), ["tab"] | ["scheda"])
}

fn plan_parts(parts: &[String], cx: &Ctx) -> Option<Plan> {
    if parts.is_empty() || parts.len() > 8 {
        return None;
    }
    let mut actions = Vec::new();
    let mut summary = Vec::new();
    let mut verb = Verb::Click; // later parts inherit the previous verb: "press 7, 8, equals"
    for part in parts {
        let (v, a, s) = plan_one(part, cx, verb)?;
        verb = v;
        actions.push(a);
        summary.push(s);
    }
    Some(Plan { actions, summary: summary.join(", ") })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verb {
    Click,
    DoubleClick,
    RightClick,
    Type,
}

fn plan_one(text: &str, cx: &Ctx, inherited: Verb) -> Option<(Verb, Action, String)> {
    let words = strip_fillers(text);
    if words.is_empty() {
        return None;
    }
    // "close the tab": the tab's own close button only shows on hover, so the
    // only "Close" on screen is the window's, which closes every tab
    // (Safari). Leave it to the model (cmd+w / ctrl+w).
    if closes_tab(&words) {
        return None;
    }
    let phrase = words.join(" ");

    // 1. The whole phrase names a unique interactive element: "equals", "bluetooth & devices".
    // 2. Verb + object.
    let (verb, object) = match split_verb(&words) {
        Some((v, rest)) => (Some(v), rest),
        None => (None, words.clone()),
    };

    if verb == Some(Verb::Type) {
        if object.is_empty() {
            return None;
        }
        // "write a shopping list…", "scrivi una mail…": something to compose,
        // not text to type verbatim (that's "type …", or "write hello").
        const COMPOSE_OPENERS: &[&str] = &["a", "an", "the", "some", "me", "un", "una", "uno", "il", "la", "lo", "le", "dei", "delle", "mi"];
        if matches!(words[0].as_str(), "write" | "scrivi") && COMPOSE_OPENERS.contains(&object[0].as_str()) {
            return None;
        }
        // "type the numbers from 1 to 300, one per line": a description of
        // the text, which the reflex would type word for word.
        if describes_text(&object.join(" ")) {
            return None;
        }
        // Type into the focused editable element (keep the original casing).
        let target = focused_editable(&cx.snap.root)?;
        let typed = original_tail(text, object.len())?;
        let t = Target { id: Some(target.id), name: non_empty(&target.name), role: None };
        return Some((Verb::Type, Action::Type { target: t, text: typed.clone() }, format!("type \"{typed}\" into {}", crate::ui::label(target))));
    }

    let effective = verb.unwrap_or(inherited);

    // Element first: a visible button named like the object wins over a shortcut
    // with the same name ("Save", "Annulla"). Also "the second tab", "the
    // checkbox next to Remember me".
    if !object.is_empty()
        && let Found::Yes(i) = find_target(cx.idx(), &object, Want::Click)
    {
        let node = cx.idx().cands[i].node;
        let t = target_of(node);
        let (action, what) = match effective {
            Verb::DoubleClick => (Action::DoubleClick(t), "double-click"),
            Verb::RightClick => (Action::RightClick(t), "right-click"),
            _ => (Action::Click(t), "click"),
        };
        return Some((effective, action, format!("{what} {}", crate::ui::label(node))));
    }

    // "turn on Wi-Fi", "uncheck Remember me", "set the email to …".
    if verb.is_none() {
        if let Some(r) = toggle_one(cx.idx(), &words) {
            return Some(r);
        }
        if let Some(r) = set_one(text, cx) {
            return Some(r);
        }
    }

    // Keys: "press enter", "invio", "press escape".
    let object_phrase = strip_articles(&object).join(" ");
    let key_object = if verb.is_some() { object_phrase.as_str() } else { phrase.as_str() };
    if let Some(keys) = key_name(key_object) {
        return Some((effective, Action::Key(keys.iter().map(|k| k.to_string()).collect()), format!("key {}", keys.join("+"))));
    }
    // Shortcut phrases: "go back", "scroll down", "seleziona tutto" (no verb prefix needed).
    if let Some(keys) = shortcut(&phrase) {
        return Some((effective, Action::Key(keys.iter().map(|k| k.to_string()).collect()), format!("key {} ({phrase})", keys.join("+"))));
    }
    None
}

/// The element on screen a name most likely means, for a name that isn't an
/// app ("open Rendimento": a page in the sidebar): the reflex's own confident
/// match, else the one interactive element within a few letter edits of it.
/// `None` when nothing is close or two are equally close.
pub fn closest_named<'a>(name: &str, snap: &'a Snapshot) -> Option<&'a UiNode> {
    let words = strip_articles(&words_of(name));
    if words.is_empty() {
        return None;
    }
    let idx = Index::new(snap);
    if let Found::Yes(i) = find_target(&idx, &words, Want::Click) {
        return Some(idx.cands[i].node);
    }
    let q = words.join(" ");
    let max = (q.chars().count() / 4).clamp(1, 3);
    let mut best: Option<(usize, &'a UiNode)> = None;
    let mut tied = false;
    let mut stack = vec![&snap.root];
    while let Some(n) = stack.pop() {
        stack.extend(n.children.iter());
        if !interactive(n) || n.name.trim().is_empty() {
            continue;
        }
        let Some(d) = crate::fuzzy::edits_within(&q, &norm_name(&n.name), max) else { continue };
        match best {
            Some((b, _)) if d > b => {}
            Some((b, _)) if d == b => tied = true,
            _ => {
                best = Some((d, n));
                tied = false;
            }
        }
    }
    best.filter(|_| !tied).map(|(_, n)| n)
}

fn target_of(node: &UiNode) -> Target {
    Target { id: Some(node.id), name: non_empty(&node.name), role: None }
}

/// Split "press 7, then plus, poi 8 e poi uguale" into commands, keeping the
/// original casing (set and type take their text from it).
fn split_commands(utterance: &str) -> Vec<String> {
    const SEPS: &[&[&str]] = &[&["and", "then"], &["then"], &["e", "poi"], &["poi"], &["after", "that"], &["dopo"]];
    let spaced = utterance.replace([',', ';'], " | ");
    let words: Vec<&str> = spaced.split_whitespace().collect();
    let mut parts = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let sep = if words[i] == "|" {
            Some(1)
        } else {
            SEPS.iter()
                .find(|s| words.len() >= i + s.len() && words[i..i + s.len()].iter().zip(s.iter()).all(|(w, p)| w.eq_ignore_ascii_case(p)))
                .map(|s| s.len())
        };
        match sep {
            Some(n) => {
                if !cur.is_empty() {
                    parts.push(cur.join(" "));
                    cur.clear();
                }
                i += n;
            }
            None => {
                cur.push(words[i]);
                i += 1;
            }
        }
    }
    if !cur.is_empty() {
        parts.push(cur.join(" "));
    }
    parts
}

/// Elided Italian articles and prepositions: "l'ultima" -> "ultima".
const ELISIONS: &[&str] = &["l'", "un'", "dell'", "all'", "nell'", "sull'", "dall'", "l’", "un’", "dell’", "all’", "nell’", "sull’", "dall’"];

fn normalize_word(w: &str) -> String {
    let mut out = String::new();
    push_word(&mut out, w);
    out
}

/// Append the normalized form of one word (lowercase, outer punctuation and
/// Italian elision dropped); `false` if nothing is left.
fn push_word(out: &mut String, w: &str) -> bool {
    let w = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '&' && c != '+');
    let w = match w.contains(['\'', '’']).then(|| ELISIONS.iter().find(|e| w.len() > e.len() && w.get(..e.len()).is_some_and(|p| p.eq_ignore_ascii_case(e)))).flatten() {
        Some(e) => &w[e.len()..],
        None => w,
    };
    if w.is_ascii() {
        out.extend(w.bytes().map(|b| b.to_ascii_lowercase() as char));
    } else {
        for c in w.chars() {
            out.extend(c.to_lowercase());
        }
    }
    !w.is_empty()
}

/// Append the normalized words of `s` joined by spaces (as [`norm_name`]).
fn push_norm(out: &mut String, s: &str) {
    let start = out.len();
    for w in s.split_whitespace() {
        let before = out.len();
        if before > start {
            out.push(' ');
        }
        if !push_word(out, w) {
            out.truncate(before);
        }
    }
}

fn words_of(text: &str) -> Vec<String> {
    text.split_whitespace().map(normalize_word).filter(|w| !w.is_empty()).collect()
}

const LEADING_FILLERS: &[&[&str]] = &[
    &["can", "you"], &["could", "you"], &["would", "you"], &["will", "you"], &["please"], &["now"], &["ok"], &["okay"],
    &["hey", "wingsuit"], &["wingsuit"], &["just"], &["go", "ahead", "and"], &["i", "want", "you", "to"],
    &["per", "favore"], &["puoi"], &["potresti"], &["ora"], &["adesso"], &["dai"], &["ok", "ora"], &["mi"], &["for", "me"],
];
const TRAILING_FILLERS: &[&[&str]] = &[&["please"], &["for", "me"], &["per", "favore"], &["grazie"], &["thanks"], &["now"], &["ora"]];

fn strip_fillers(text: &str) -> Vec<String> {
    strip_filler_words(words_of(text))
}

fn strip_filler_words(mut w: Vec<String>) -> Vec<String> {
    loop {
        let before = w.len();
        for f in LEADING_FILLERS {
            if w.len() > f.len() && w.iter().take(f.len()).map(String::as_str).eq(f.iter().copied()) {
                w.drain(..f.len());
            }
        }
        for f in TRAILING_FILLERS {
            if w.len() > f.len() && w[w.len() - f.len()..].iter().map(String::as_str).eq(f.iter().copied()) {
                w.truncate(w.len() - f.len());
            }
        }
        if w.len() == before {
            return w;
        }
    }
}

const ARTICLES: &[&str] =
    &["the", "a", "an", "il", "lo", "la", "i", "gli", "le", "l", "un", "una", "uno", "on", "su", "sul", "sulla", "sullo", "sui", "di", "del", "della", "to", "my", "mio", "mia", "miei", "mie"];
const ROLE_WORDS: &[&str] =
    &["button", "pulsante", "tasto", "bottone", "link", "tab", "scheda", "icon", "icona", "item", "voce", "option", "opzione", "folder", "cartella"];

/// For key names: "il tasto invio" -> "invio".
fn strip_articles(words: &[String]) -> Vec<String> {
    let mut w: Vec<String> = words.to_vec();
    while w.len() > 1 && ARTICLES.contains(&w[0].as_str()) {
        w.remove(0);
    }
    // "the save button" -> "save"
    if w.len() > 1 && ROLE_WORDS.contains(&w[w.len() - 1].as_str()) {
        w.pop();
    }
    if w.len() > 1 && ROLE_WORDS.contains(&w[0].as_str()) {
        w.remove(0);
    }
    w
}

/// Drop leading words in `set` (keeps at least one word).
fn strip_leading(words: &[String], set: &[&str]) -> Vec<String> {
    let skip = words.iter().take_while(|w| set.contains(&w.as_str())).count().min(words.len().saturating_sub(1));
    words[skip..].to_vec()
}

fn starts_with(words: &[String], pat: &[&str]) -> bool {
    words.len() >= pat.len() && words.iter().zip(pat).all(|(w, p)| w == p)
}

fn split_verb(words: &[String]) -> Option<(Verb, Vec<String>)> {
    let table: &[(&[&str], Verb)] = &[
        (&["double", "click"], Verb::DoubleClick),
        (&["double", "click", "on"], Verb::DoubleClick),
        (&["doppio", "clic", "su"], Verb::DoubleClick),
        (&["doppio", "click", "su"], Verb::DoubleClick),
        (&["right", "click"], Verb::RightClick),
        (&["right", "click", "on"], Verb::RightClick),
        (&["clic", "destro", "su"], Verb::RightClick),
        (&["tasto", "destro", "su"], Verb::RightClick),
        (&["click", "on"], Verb::Click),
        (&["clicca", "su"], Verb::Click),
        (&["clicca"], Verb::Click),
        (&["click"], Verb::Click),
        (&["press"], Verb::Click),
        (&["tap"], Verb::Click),
        (&["hit"], Verb::Click),
        (&["select"], Verb::Click),
        (&["choose"], Verb::Click),
        (&["open"], Verb::Click),
        (&["premi"], Verb::Click),
        (&["tocca"], Verb::Click),
        (&["schiaccia"], Verb::Click),
        (&["seleziona"], Verb::Click),
        (&["apri"], Verb::Click),
        (&["vai", "su"], Verb::Click),
        (&["go", "to"], Verb::Click),
        (&["vai", "a"], Verb::Click),
        (&["vai", "in"], Verb::Click),
        (&["type"], Verb::Type),
        (&["write"], Verb::Type),
        (&["scrivi"], Verb::Type),
        (&["digita"], Verb::Type),
    ];
    // Longest match first.
    let mut best: Option<(&[&str], Verb)> = None;
    for (pat, v) in table {
        if starts_with(words, pat) && best.is_none_or(|(b, _)| pat.len() > b.len()) {
            best = Some((pat, *v));
        }
    }
    best.map(|(pat, v)| (v, words[pat.len()..].to_vec()))
}

const DIGITS: &[(&str, &str)] = &[
    ("0", "zero"), ("1", "one"), ("2", "two"), ("3", "three"), ("4", "four"), ("5", "five"), ("6", "six"), ("7", "seven"), ("8", "eight"), ("9", "nine"),
];

/// Words that name the same button in different apps (Windows Calculator
/// says "Plus" and "Multiply by", macOS Calculator "Add" and "Multiply").
const ALIASES: &[&[&str]] = &[
    &["plus", "add", "più", "piu"],
    &["minus", "subtract", "meno"],
    &["multiply by", "multiply", "times", "multiplied by", "x", "per"],
    &["divide by", "divide", "divided by", "diviso"],
    &["equals", "equal", "is", "uguale"],
    &["all clear", "clear", "ac"],
    &["percent", "per cent", "percentage", "percento"],
];

/// Other names for the same button: digit words ("seven" <-> "7") and
/// [`ALIASES`]. `name` is lowercase; the result excludes it.
pub(crate) fn aliases_of(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (d, w) in DIGITS {
        if name == *d {
            out.push(w.to_string());
        } else if name == *w {
            out.push(d.to_string());
        }
    }
    if let Some(group) = ALIASES.iter().find(|g| g.contains(&name)) {
        out.extend(group.iter().filter(|a| **a != name).map(|a| a.to_string()));
    }
    out
}

fn norm_name(s: &str) -> String {
    words_of(s).join(" ")
}

fn interactive(n: &UiNode) -> bool {
    (n.actionable || n.editable) && n.enabled && !n.secret
}

// ── Scored element matching ─────────────────────────────────────────────────

/// The lowest score the reflex acts on. Token matches score
/// `30 + 30·(how well the spoken words matched) + 30·(how much of the name
/// they cover) + 5 if they start the name`: one spoken word on a two-word
/// name scores 75–80 ("bluetooth" -> "Bluetooth & devices"), one word lost
/// inside a three-word name 70, a lone fuzzy word 71 or less. So a single
/// word must hit a short name, start a name, or be an exact name; longer or
/// vaguer guesses go to the model.
const ACT_MIN: f32 = 72.0;
/// How far the best element must beat the runner-up. Exact (100) against
/// another element containing the word (≤ 90) passes; two elements that
/// match about equally ("Search" button and "Search" box, "Save" vs "Save
/// as" for "save as copy") don't — the model, which sees context, decides.
const MARGIN: f32 = 10.0;
/// Exact normalized name.
const SCORE_EXACT: f32 = 100.0;
/// Exact once bracketed text is dropped: "Downloads (pinned)".
const SCORE_CORE: f32 = 97.0;
/// Digit word or another app's word for the button ("7" <-> "Seven", "times" -> "Multiply by").
const SCORE_ALIAS: f32 = 96.0;
/// Same letters, different spacing/hyphens: "wi fi" -> "Wi-Fi", "blue tooth" -> "Bluetooth".
const SCORE_SQUASHED: f32 = 95.0;
/// English <-> Italian UI word: "annulla" -> "Cancel".
const SCORE_TRANSLATED: f32 = 94.0;
/// Token matches never reach a whole-name match.
const TOKEN_MAX: f32 = 90.0;
/// An explicit role word that fits ("the settings tab" -> TabItem) or doesn't.
const ROLE_BONUS: f32 = 8.0;
const ROLE_PENALTY: f32 = 10.0;
/// Names longer than this many words aren't controls a short phrase names
/// (paragraphs, long link texts); they're skipped by token matching.
const MAX_NAME_TOKENS: usize = 24;
/// Anchor elements that share a name (a label and its field) must sit this
/// close (centre to centre, px) to count as one anchor.
const ANCHOR_CLUSTER_PX: i32 = 140;
/// Spatial search: the nearest element must be within this weighted
/// distance (px) of the anchor...
const MAX_REACH_PX: f32 = 300.0;
/// ...and the runner-up at least this much farther (ratio, plus slack in px
/// so two elements a few pixels apart don't pass on a tiny ratio).
const WIN_RATIO: f32 = 1.5;
const WIN_SLACK_PX: f32 = 12.0;

/// Connector words a spoken name may add or drop ("bluetooth and devices"
/// for "Bluetooth & devices"); they never count as matched or unmatched.
const OPTIONAL: &[&str] = &["and", "of", "the", "e", "di", "del", "della"];

/// Common UI words in English and Italian. A word may sit in several groups;
/// matching isn't transitive ("invia" matches "Send" and "Submit", but
/// "send" doesn't match "Submit").
const TRANSLATIONS: &[&[&str]] = &[
    &["ok", "okay", "va bene"],
    &["cancel", "annulla"],
    &["save", "salva"],
    &["save as", "salva con nome"],
    &["close", "chiudi"],
    &["open", "apri"],
    &["settings", "impostazioni"],
    &["preferences", "preferenze"],
    &["search", "cerca", "ricerca"],
    &["next", "avanti", "successivo"],
    &["back", "indietro"],
    &["previous", "precedente"],
    &["send", "invia"],
    &["submit", "invia"],
    &["delete", "elimina"],
    &["remove", "rimuovi"],
    &["yes", "sì", "si"],
    &["apply", "applica"],
    &["done", "fatto"],
    &["finish", "fine"],
    &["continue", "continua"],
    &["edit", "modifica"],
    &["new", "nuovo", "nuova"],
    &["add", "aggiungi"],
    &["copy", "copia"],
    &["paste", "incolla"],
    &["cut", "taglia"],
    &["print", "stampa"],
    &["help", "aiuto"],
    &["share", "condividi"],
    &["download", "scarica"],
    &["upload", "carica"],
    &["sign in", "log in", "login", "accedi"],
    &["sign out", "log out", "logout", "esci"],
    &["exit", "quit", "esci"],
    &["refresh", "aggiorna"],
    &["reply", "rispondi"],
    &["forward", "inoltra"],
    &["accept", "accetta"],
    &["decline", "rifiuta"],
    &["confirm", "conferma"],
    &["name", "nome"],
    &["user", "utente"],
    &["message", "messaggio"],
    &["network", "rete"],
    &["devices", "dispositivi"],
    &["device", "dispositivo"],
    &["notifications", "notifiche"],
    &["language", "lingua"],
    &["sound", "suono"],
    &["display", "schermo"],
    &["view", "visualizza"],
    &["tools", "strumenti"],
    &["insert", "inserisci"],
];

fn translations_of(w: &str) -> impl Iterator<Item = &'static str> + '_ {
    TRANSLATIONS.iter().filter(move |g| g.contains(&w)).flat_map(|g| g.iter().copied()).filter(move |t| *t != w)
}

/// Words of a name for matching: letters and digits only, connectors dropped.
fn tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()).map(str::to_lowercase).filter(|t| !OPTIONAL.contains(&t.as_str())).collect()
}

/// Singular/plural-insensitive stem, English then Italian: "devices" ->
/// "devic" = "device"; "impostazioni" -> "impostazion" = "impostazione".
fn stem(w: &str) -> String {
    let (len, y) = stem_parts(w);
    let mut s = w[..len].to_string();
    if y {
        s.push('y');
    }
    s
}

/// The stem as a prefix of `w` (byte length) plus whether it ends in an added "y".
fn stem_parts(w: &str) -> (usize, bool) {
    let mut len = w.len();
    let mut y = false;
    if w.len() > 4 && w.ends_with("ies") {
        len -= 3;
        y = true;
    } else if ["sses", "xes", "ches", "shes", "zes"].iter().any(|e| w.ends_with(e)) {
        len -= 2;
    } else if w.len() > 3 && w.ends_with('s') && !w.ends_with("ss") {
        len -= 1;
    }
    if !y && w[..len].chars().count() > 4 && w[..len].ends_with(['a', 'e', 'i', 'o']) {
        len -= 1;
    }
    (len, y)
}

/// A slice of [`Index::text`].
#[derive(Debug, Clone, Copy, Default)]
struct Span(u32, u32);

/// One element of the snapshot, its name prepared for matching. The strings
/// live in one shared buffer: a snapshot has hundreds of elements, and a
/// heap allocation per word would cost more than all the matching.
struct Cand<'a> {
    node: &'a UiNode,
    parent: Option<usize>,
    /// Normalized name (as `norm_name`).
    norm: Span,
    /// Normalized name without bracketed text: "downloads (pinned)" -> "downloads".
    core: Span,
    /// Range of this name's words in [`Index::toks`]; `None` past [`MAX_NAME_TOKENS`].
    toks: Option<(u32, u32)>,
}

struct Index<'a> {
    cands: Vec<Cand<'a>>,
    text: String,
    /// Each name word and its stem.
    toks: Vec<(Span, Span)>,
}

impl<'a> Index<'a> {
    fn new(snap: &'a Snapshot) -> Self {
        let mut idx = Index { cands: Vec::with_capacity(snap.node_count + 1), text: String::with_capacity(snap.node_count * 48), toks: Vec::new() };
        idx.walk(&snap.root, None);
        idx
    }

    fn walk(&mut self, n: &'a UiNode, parent: Option<usize>) {
        let span = |text: &String, start: usize| Span(start as u32, text.len() as u32);
        let start = self.text.len();
        push_norm(&mut self.text, &n.name);
        let norm = span(&self.text, start);
        let mut core = norm;
        if n.name.contains(['(', '[']) {
            let start = self.text.len();
            push_norm(&mut self.text, &strip_brackets(&n.name));
            if self.text.len() > start {
                core = span(&self.text, start);
            }
        }
        // Words of the core name, each with its stem.
        let first = self.toks.len();
        let mut too_long = false;
        let mut at = core.0 as usize;
        let end = core.1 as usize;
        while at < end {
            let rest = &self.text[at..end];
            let Some(skip) = rest.find(|c: char| c.is_alphanumeric()) else { break };
            let w0 = at + skip;
            let len = self.text[w0..end].find(|c: char| !c.is_alphanumeric()).unwrap_or(end - w0);
            at = w0 + len;
            if OPTIONAL.contains(&&self.text[w0..w0 + len]) {
                continue;
            }
            if self.toks.len() - first == MAX_NAME_TOKENS {
                too_long = true;
                break;
            }
            let (slen, y) = stem_parts(&self.text[w0..w0 + len]);
            let stem = if y {
                let s0 = self.text.len();
                self.text.extend_from_within(w0..w0 + slen);
                self.text.push('y');
                span(&self.text, s0)
            } else {
                Span(w0 as u32, (w0 + slen) as u32)
            };
            self.toks.push((Span(w0 as u32, (w0 + len) as u32), stem));
        }
        let toks = if too_long {
            self.toks.truncate(first);
            None
        } else {
            Some((first as u32, self.toks.len() as u32))
        };
        let me = self.cands.len();
        self.cands.push(Cand { node: n, parent, norm, core, toks });
        for c in &n.children {
            self.walk(c, Some(me));
        }
    }

    fn s(&self, sp: Span) -> &str {
        &self.text[sp.0 as usize..sp.1 as usize]
    }

    fn norm(&self, i: usize) -> &str {
        self.s(self.cands[i].norm)
    }

    fn words(&self, i: usize) -> Option<&[(Span, Span)]> {
        self.cands[i].toks.map(|(a, b)| &self.toks[a as usize..b as usize])
    }

    fn is_ancestor(&self, a: usize, b: usize) -> bool {
        let mut p = self.cands[b].parent;
        while let Some(x) = p {
            if x == a {
                return true;
            }
            p = self.cands[x].parent;
        }
        false
    }

    /// Same element, or one inside the other.
    fn related(&self, a: usize, b: usize) -> bool {
        a == b || self.is_ancestor(a, b) || self.is_ancestor(b, a)
    }

    fn rect(&self, i: usize) -> Rect {
        self.cands[i].node.rect
    }
}

fn strip_brackets(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

struct QTok {
    text: String,
    stem: String,
    /// Translations and digit words.
    alts: Vec<&'static str>,
}

/// A spoken name prepared for matching.
struct Query {
    phrase: String,
    squashed: String,
    aliases: Vec<String>,
    translations: Vec<&'static str>,
    toks: Vec<QTok>,
    /// Neighbouring spoken tokens joined: "blue"+"tooth".
    pairs: Vec<String>,
}

impl Query {
    fn new(words: &[String]) -> Self {
        let phrase = words.join(" ");
        let toks: Vec<String> = tokens(&phrase);
        let pairs = toks.windows(2).map(|p| format!("{}{}", p[0], p[1])).collect();
        let toks = toks
            .into_iter()
            .map(|t| {
                let mut alts: Vec<&'static str> = translations_of(&t).collect();
                for (d, w) in DIGITS {
                    if t == *d {
                        alts.push(w);
                    } else if t == *w {
                        alts.push(d);
                    }
                }
                QTok { stem: stem(&t), alts, text: t }
            })
            .collect();
        Query {
            squashed: phrase.chars().filter(|c| c.is_alphanumeric()).collect(),
            aliases: aliases_of(&phrase),
            translations: translations_of(&phrase).collect(),
            phrase,
            toks,
            pairs,
        }
    }
}

/// How well one spoken word matches one word of a name (0 = not at all).
fn token_quality(q: &QTok, name: &str, name_stem: &str) -> f32 {
    if q.text == name {
        return 1.0;
    }
    if q.alts.contains(&name) {
        return 0.95;
    }
    let (ql, nl) = (q.text.chars().count(), name.chars().count());
    if ql >= 4 && nl >= 4 && q.stem == name_stem {
        return 0.9;
    }
    // Speech-to-text slips on longer words ("blutooth", "notifcations"):
    // same first letter, one edit (two for long words). Short words are
    // left alone: "close" vs "clone" are both real words.
    let shorter = ql.min(nl);
    if shorter >= 6 && q.text.chars().next() == name.chars().next() {
        let max = if shorter >= 10 { 2 } else { 1 };
        if let Some(n) = crate::fuzzy::word_edits_within(&q.text, name, max) {
            return match (shorter, n) {
                (8.., 1) | (10.., 2) => 0.8,
                // 6-7 letters: only helps inside a longer phrase (a lone
                // fuzzy word stays under ACT_MIN).
                _ => 0.6,
            };
        }
    }
    0.0
}

/// Every spoken word must match a different word of the name; 0 otherwise.
fn token_score(q: &Query, idx: &Index, ci: usize) -> f32 {
    let qt = &q.toks;
    let Some(nt) = idx.words(ci) else { return 0.0 };
    if qt.is_empty() || nt.is_empty() {
        return 0.0;
    }
    let word = |k: usize| idx.s(nt[k].0);
    let mut used: u32 = 0;
    let (mut qsum, mut nsum, mut prefix) = (0.0f32, 0.0f32, false);
    let mut i = 0;
    while i < qt.len() {
        // "blue tooth" -> "Bluetooth"
        if i + 1 < qt.len()
            && let Some(k) = (0..nt.len()).find(|&k| used & (1 << k) == 0 && word(k) == q.pairs[i])
        {
            used |= 1 << k;
            qsum += 2.0;
            nsum += 1.0;
            prefix |= i == 0 && k == 0;
            i += 2;
            continue;
        }
        // (quality, first name word, mask)
        let mut best = (0.0f32, 0usize, 0u32);
        for k in 0..nt.len() {
            if used & (1 << k) != 0 {
                continue;
            }
            let qual = token_quality(&qt[i], word(k), idx.s(nt[k].1));
            if qual > best.0 {
                best = (qual, k, 1 << k);
            }
            // "wifi" -> "Wi-Fi"
            let t = qt[i].text.as_str();
            if best.0 < 1.0 && k + 1 < nt.len() && used & (1 << (k + 1)) == 0 && {
                let (a, b) = (word(k), word(k + 1));
                t.len() == a.len() + b.len() && t.starts_with(a) && t.ends_with(b)
            } {
                best = (1.0, k, (1 << k) | (1 << (k + 1)));
            }
        }
        if best.0 <= 0.0 {
            return 0.0;
        }
        used |= best.2;
        qsum += best.0;
        nsum += best.0 * best.2.count_ones() as f32;
        prefix |= i == 0 && best.1 == 0;
        i += 1;
    }
    let avg_q = qsum / qt.len() as f32;
    let cov_n = (nsum / nt.len() as f32).min(1.0);
    (30.0 + 30.0 * avg_q + 30.0 * cov_n + if prefix { 5.0 } else { 0.0 }).min(TOKEN_MAX)
}

/// How well the spoken name matches the element's name, role aside.
fn name_score(q: &Query, idx: &Index, ci: usize) -> f32 {
    let c = &idx.cands[ci];
    let (norm, core) = (idx.s(c.norm), idx.s(c.core));
    if norm.is_empty() || q.phrase.is_empty() {
        return 0.0;
    }
    if norm == q.phrase {
        SCORE_EXACT
    } else if core == q.phrase {
        SCORE_CORE
    } else if q.aliases.iter().any(|a| a == norm || a == core) {
        SCORE_ALIAS
    } else if q.squashed.len() >= 4 && core.len() >= q.squashed.len() && core.chars().filter(|c| c.is_alphanumeric()).eq(q.squashed.chars()) {
        SCORE_SQUASHED
    } else if q.translations.contains(&core) {
        SCORE_TRANSLATED
    } else {
        token_score(q, idx, ci)
    }
}

fn score(q: &Query, idx: &Index, ci: usize, kind: Kind) -> f32 {
    let base = name_score(q, idx, ci);
    if base <= 0.0 {
        return 0.0;
    }
    base + kind.adjust(&idx.cands[ci].node.role)
}
/// What an element reference names, from its role word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Any,
    Button,
    Link,
    Tab,
    CheckBox,
    Radio,
    Field,
    Switch,
    Menu,
    Item,
    Folder,
}

impl Kind {
    /// Shared role names (see the backends' role maps).
    fn roles(self) -> &'static [&'static str] {
        match self {
            Kind::Any => &[],
            Kind::Button => &["Button", "SplitButton"],
            Kind::Link => &["Hyperlink"],
            Kind::Tab => &["TabItem"],
            Kind::CheckBox => &["CheckBox"],
            Kind::Radio => &["RadioButton"],
            Kind::Field => &["Edit", "ComboBox"],
            Kind::Switch => &["CheckBox", "Button"],
            Kind::Menu => &["MenuItem"],
            Kind::Item => &["ListItem", "TreeItem", "DataItem"],
            Kind::Folder => &["TreeItem", "ListItem"],
        }
    }

    fn specific(self) -> bool {
        self != Kind::Any
    }

    fn has(self, role: &str) -> bool {
        self.roles().contains(&role)
    }

    fn adjust(self, role: &str) -> f32 {
        match self {
            Kind::Any => 0.0,
            k if k.has(role) => ROLE_BONUS,
            _ => -ROLE_PENALTY,
        }
    }
}

/// Role words, longest first.
const ROLE_PHRASES: &[(&[&str], Kind)] = &[
    (&["casella", "di", "controllo"], Kind::CheckBox),
    (&["casella", "di", "testo"], Kind::Field),
    (&["voce", "di", "menu"], Kind::Menu),
    (&["voce", "di", "menù"], Kind::Menu),
    (&["check", "box"], Kind::CheckBox),
    (&["text", "box"], Kind::Field),
    (&["text", "field"], Kind::Field),
    (&["radio", "button"], Kind::Radio),
    (&["menu", "item"], Kind::Menu),
    (&["button"], Kind::Button),
    (&["pulsante"], Kind::Button),
    (&["bottone"], Kind::Button),
    (&["tasto"], Kind::Button),
    (&["link"], Kind::Link),
    (&["collegamento"], Kind::Link),
    (&["tab"], Kind::Tab),
    (&["scheda"], Kind::Tab),
    (&["checkbox"], Kind::CheckBox),
    (&["casella"], Kind::CheckBox),
    (&["radio"], Kind::Radio),
    (&["field"], Kind::Field),
    (&["box"], Kind::Field),
    (&["textbox"], Kind::Field),
    (&["input"], Kind::Field),
    (&["campo"], Kind::Field),
    (&["switch"], Kind::Switch),
    (&["toggle"], Kind::Switch),
    (&["interruttore"], Kind::Switch),
    (&["menu"], Kind::Menu),
    (&["item"], Kind::Item),
    (&["elemento"], Kind::Item),
    (&["voce"], Kind::Item),
    (&["folder"], Kind::Folder),
    (&["cartella"], Kind::Folder),
    (&["icon"], Kind::Any),
    (&["icona"], Kind::Any),
    (&["option"], Kind::Any),
    (&["opzione"], Kind::Any),
];

/// "the save button" / "il pulsante salva" -> (Button, ["save"]). A lone role
/// word stays the name ("tab" may be the Tab key).
fn split_role(words: &[String]) -> (Kind, Vec<String>) {
    split_role_in(words, false)
}

/// Like [`split_role`], but a lone role word is just the role ("the second
/// *tab*", "the *checkbox* next to …").
fn split_role_in(words: &[String], role_alone: bool) -> (Kind, Vec<String>) {
    let min = usize::from(!role_alone);
    for (pat, kind) in ROLE_PHRASES {
        if words.len() >= pat.len() + min && words[words.len() - pat.len()..].iter().zip(pat.iter()).all(|(w, p)| w == p) {
            return (*kind, words[..words.len() - pat.len()].to_vec());
        }
    }
    for (pat, kind) in ROLE_PHRASES {
        if words.len() > pat.len() && starts_with(words, pat) {
            return (*kind, strip_leading(&words[pat.len()..], ARTICLES));
        }
    }
    (Kind::Any, words.to_vec())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    /// Anything clickable or editable.
    Click,
    /// A text field (`set`).
    Field,
    /// Something with an on/off state.
    Toggle,
}

impl Want {
    fn accepts(self, n: &UiNode) -> bool {
        match self {
            Want::Click => n.actionable || n.editable,
            Want::Field => n.editable && matches!(n.role.as_str(), "Edit" | "ComboBox"),
            Want::Toggle => n.actionable && !n.editable,
        }
    }
}

/// The outcome of looking for an element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    /// This element (index into [`Index::cands`]).
    Yes(usize),
    /// The words clearly name an element the reflex must not touch
    /// (disabled, secret): stop, don't look for a lesser match.
    Refused,
    No,
}

fn refuse_check(idx: &Index, i: usize) -> Found {
    let n = idx.cands[i].node;
    if n.enabled && !n.secret { Found::Yes(i) } else { Found::Refused }
}

/// The element `words` refer to: by name ("the save button"), by position
/// relative to another ("the checkbox next to Remember me"), by ordinal
/// ("the second tab"), or by a nearby label ("set Username to …" when the
/// field has no name of its own).
fn find_target(idx: &Index, words: &[String], want: Want) -> Found {
    let ws = strip_leading(words, ARTICLES);
    if ws.is_empty() {
        return Found::No;
    }
    let (kind, name) = split_role(&ws);
    // The words as said first ("Option 12" is a name, not "option" + "12"),
    // then without the role word ("the save button").
    if name.len() < ws.len() {
        match pick_named(idx, &ws, Kind::Any, want) {
            Found::No => {}
            f => return f,
        }
    }
    if !name.is_empty() {
        match pick_named(idx, &name, kind, want) {
            Found::No => {}
            f => return f,
        }
    }
    if let Some((left, dir, right)) = split_relation(&ws) {
        return spatial(idx, &left, dir, &right, want);
    }
    if let Some((n, rest)) = split_ordinal(&ws) {
        return ordinal(idx, n, &rest, want);
    }
    if !name.is_empty() && (want != Want::Click || kind.specific()) {
        return by_label(idx, &name, kind, want);
    }
    Found::No
}

fn pick_named(idx: &Index, name: &[String], kind: Kind, want: Want) -> Found {
    let q = Query::new(name);
    let scored: Vec<(usize, f32, f32)> = idx
        .cands
        .iter()
        .enumerate()
        .filter(|(_, c)| want.accepts(c.node) && (want != Want::Toggle || kind == Kind::Any || kind.has(&c.node.role) || kind == Kind::Switch))
        .filter_map(|(i, c)| {
            let base = name_score(&q, idx, i);
            (base > 0.0).then(|| (i, base + kind.adjust(&c.node.role), base))
        })
        .collect();
    match choose(idx, &scored) {
        Some(i) => refuse_check(idx, i),
        None => Found::No,
    }
}

/// The clear winner among scored elements `(index, score, name score)`.
fn choose(idx: &Index, scored: &[(usize, f32, f32)]) -> Option<usize> {
    const TIE: f32 = 0.01;
    let best = scored.iter().map(|s| s.1).fold(0.0f32, f32::max);
    if best < ACT_MIN {
        return None;
    }
    let top: Vec<usize> = scored.iter().filter(|s| s.1 >= best - TIE).map(|s| s.0).collect();
    let mut set_aside: Vec<usize> = Vec::new();
    let chosen = if top.len() == 1 {
        top[0]
    } else if let Some(d) = top.iter().copied().find(|&d| top.iter().all(|&o| o == d || idx.is_ancestor(o, d))) {
        // One element nested in another with the same name (a list item
        // around its link): the innermost is the control.
        d
    } else if top.iter().all(|&t| idx.norm(t) == idx.norm(top[0])) {
        // Identical duplicates (File Explorer's breadcrumb and toolbar both
        // say "Documents") next to exactly one element that is that name plus
        // a bracketed note ("Documents (pinned)" in the navigation pane): that
        // one is the place the user means.
        let alt: Vec<usize> = scored.iter().filter(|s| !top.contains(&s.0) && s.2 == SCORE_CORE).map(|s| s.0).collect();
        if alt.len() != 1 {
            return None;
        }
        set_aside = top;
        alt[0]
    } else {
        return None;
    };
    let chosen_score = scored.iter().find(|s| s.0 == chosen).map_or(0.0, |s| s.1);
    let runner = scored.iter().filter(|s| !set_aside.contains(&s.0) && !idx.related(s.0, chosen)).map(|s| s.1).fold(0.0f32, f32::max);
    (chosen_score >= ACT_MIN && chosen_score - runner >= MARGIN).then_some(chosen)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    Next,
    Below,
    Above,
    Right,
    Left,
}

const RELATIONS: &[(&[&str], Dir)] = &[
    (&["to", "the", "right", "of"], Dir::Right),
    (&["on", "the", "right", "of"], Dir::Right),
    (&["right", "of"], Dir::Right),
    (&["alla", "destra"], Dir::Right),
    (&["a", "destra"], Dir::Right),
    (&["to", "the", "left", "of"], Dir::Left),
    (&["on", "the", "left", "of"], Dir::Left),
    (&["left", "of"], Dir::Left),
    (&["alla", "sinistra"], Dir::Left),
    (&["a", "sinistra"], Dir::Left),
    (&["next", "to"], Dir::Next),
    (&["beside"], Dir::Next),
    (&["near"], Dir::Next),
    (&["accanto"], Dir::Next),
    (&["vicino"], Dir::Next),
    (&["di", "fianco"], Dir::Next),
    (&["a", "fianco"], Dir::Next),
    (&["below"], Dir::Below),
    (&["under"], Dir::Below),
    (&["underneath"], Dir::Below),
    (&["beneath"], Dir::Below),
    (&["sotto"], Dir::Below),
    (&["above"], Dir::Above),
    (&["over"], Dir::Above),
    (&["sopra"], Dir::Above),
];

/// Words between a relation and its anchor: "a destra *del* campo", "accanto *a*".
const ANCHOR_LEAD: &[&str] = &[
    "the", "a", "an", "of", "to", "il", "lo", "la", "i", "gli", "le", "l", "di", "del", "dello", "della", "dei", "degli", "delle", "al", "allo", "alla", "ai",
    "agli", "alle", "dal", "dallo", "dalla", "da", "un", "una", "uno",
];

/// "checkbox next to remember me" -> (["checkbox"], Next, ["remember", "me"]).
fn split_relation(ws: &[String]) -> Option<(Vec<String>, Dir, Vec<String>)> {
    for p in 1..ws.len() {
        if let Some((pat, dir)) = RELATIONS.iter().filter(|(pat, _)| starts_with(&ws[p..], pat)).max_by_key(|(pat, _)| pat.len()) {
            let right = strip_leading(&ws[p + pat.len()..], ANCHOR_LEAD);
            if right.is_empty() || ANCHOR_LEAD.contains(&right[0].as_str()) {
                return None;
            }
            return Some((ws[..p].to_vec(), *dir, right));
        }
    }
    None
}

/// The element of the wanted role nearest the anchor in a direction.
fn spatial(idx: &Index, left: &[String], dir: Dir, right: &[String], want: Want) -> Found {
    let (tkind, mut tname) = split_role_in(&strip_leading(left, ARTICLES), true);
    if matches!(tname.as_slice(), [w] if ["one", "quello", "quella"].contains(&w.as_str())) {
        tname.clear();
    }
    if !tkind.specific() && tname.is_empty() {
        return Found::No;
    }
    let (akind, aname) = split_role(right);
    let Some(anchor) = anchor_group(idx, &aname, akind, ACT_MIN, false) else { return Found::No };
    let tq = (!tname.is_empty()).then(|| Query::new(&tname));
    let eligible = |i: usize| {
        let c = &idx.cands[i];
        want.accepts(c.node)
            && (!tkind.specific() || tkind.has(&c.node.role))
            && tq.as_ref().is_none_or(|q| name_score(q, idx, i) >= ACT_MIN)
            && !c.node.rect.is_empty()
    };
    nearest(idx, &anchor, dir, &eligible)
}

/// The anchor of a spatial phrase: the elements best matching `name`, as
/// one group when they sit together (a label and the field it names). Any
/// element counts, static text included; `labels_only` keeps static text.
fn anchor_group(idx: &Index, name: &[String], kind: Kind, min: f32, labels_only: bool) -> Option<Vec<usize>> {
    if name.is_empty() {
        return None;
    }
    let q = Query::new(name);
    let scored: Vec<(usize, f32)> = idx
        .cands
        .iter()
        .enumerate()
        // Not the window itself (its title often repeats a button's name).
        .filter(|(i, c)| *i != 0 && (!labels_only || matches!(c.node.role.as_str(), "Text" | "Heading")))
        .filter_map(|(i, _)| {
            let s = score(&q, idx, i, kind);
            (s > 0.0).then_some((i, s))
        })
        .collect();
    let best = scored.iter().map(|s| s.1).fold(0.0f32, f32::max);
    if best < min {
        return None;
    }
    let mut group: Vec<usize> = scored.iter().filter(|s| s.1 >= best - 0.5).map(|s| s.0).collect();
    // A container named like its content is not the reference point.
    let inner = group.clone();
    group.retain(|&g| !inner.iter().any(|&o| o != g && idx.is_ancestor(g, o)));
    let runner = scored.iter().filter(|s| !group.iter().any(|&g| idx.related(g, s.0))).map(|s| s.1).fold(0.0f32, f32::max);
    if best - runner < MARGIN {
        return None;
    }
    let centers: Vec<(i32, i32)> = group.iter().map(|&g| idx.rect(g)).filter(|r| !r.is_empty()).map(|r| r.center()).collect();
    if centers.is_empty() {
        return None;
    }
    let spread = centers.iter().flat_map(|a| centers.iter().map(move |b| (a.0 - b.0).abs().max((a.1 - b.1).abs()))).max().unwrap_or(0);
    (spread <= ANCHOR_CLUSTER_PX).then_some(group)
}

/// The eligible element in direction `dir` from the anchor, if one is clearly
/// nearest. An eligible element that *is* the anchor, or contains it, is the
/// answer for "next to" (a checkbox labelled "Remember me" is the checkbox next
/// to Remember me); for a direction it makes the phrase ambiguous (is "the
/// field under Email" the Email field or the one after it?).
fn nearest(idx: &Index, anchor: &[usize], dir: Dir, eligible: &dyn Fn(usize) -> bool) -> Found {
    let mut owners: Vec<usize> = Vec::new();
    for &a in anchor {
        let mut cur = Some(a);
        for _ in 0..4 {
            let Some(i) = cur else { break };
            if eligible(i) && !owners.contains(&i) {
                owners.push(i);
                break;
            }
            cur = idx.cands[i].parent;
        }
    }
    let mut from: Vec<usize> = anchor.to_vec();
    if !owners.is_empty() {
        if dir == Dir::Next {
            return if owners.len() == 1 { refuse_check(idx, owners[0]) } else { Found::No };
        }
        if anchor.iter().any(|a| !owners.contains(a)) {
            return Found::No;
        }
        from = owners;
    }
    let Some(abox) = union(from.iter().map(|&i| idx.rect(i))) else { return Found::No };
    let mut costs: Vec<(f32, usize)> = (0..idx.cands.len())
        .filter(|&i| eligible(i) && !anchor.iter().any(|&a| a == i || idx.is_ancestor(i, a)))
        .filter_map(|i| direction_cost(dir, &abox, &idx.rect(i)).map(|c| (c, i)))
        .collect();
    costs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let Some(&(best, bi)) = costs.first() else { return Found::No };
    if best > MAX_REACH_PX {
        return Found::No;
    }
    if let Some(&(second, _)) = costs.iter().skip(1).find(|c| !idx.related(c.1, bi))
        && second < best * WIN_RATIO + WIN_SLACK_PX
    {
        return Found::No;
    }
    refuse_check(idx, bi)
}

fn union(mut rects: impl Iterator<Item = Rect>) -> Option<Rect> {
    let first = rects.find(|r| !r.is_empty())?;
    Some(rects.filter(|r| !r.is_empty()).fold(first, |a, b| Rect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }))
}

fn gap(a0: i32, a1: i32, b0: i32, b1: i32) -> f32 {
    (b0 - a1).max(a0 - b1).max(0) as f32
}

/// How far `t` is from anchor `a` in direction `dir` (weighted px), or `None`
/// if it isn't in that direction.
fn direction_cost(dir: Dir, a: &Rect, t: &Rect) -> Option<f32> {
    let (cx, cy) = t.center();
    let gx = gap(a.left, a.right, t.left, t.right);
    let gy = gap(a.top, a.bottom, t.top, t.bottom);
    let tall = (a.bottom - a.top).max(t.bottom - t.top) as f32;
    // Off to the side by more than this is another column, not "below".
    const COLUMN_PX: f32 = 250.0;
    match dir {
        Dir::Next => Some(gx + 3.0 * gy),
        Dir::Below => (cy > a.bottom - 2 && gx <= COLUMN_PX).then(|| (t.top - a.bottom).max(0) as f32 + 2.0 * gx),
        Dir::Above => (cy < a.top + 2 && gx <= COLUMN_PX).then(|| (a.top - t.bottom).max(0) as f32 + 2.0 * gx),
        Dir::Right => (cx > a.right - 2 && gy <= tall).then(|| (t.left - a.right).max(0) as f32 + 3.0 * gy),
        Dir::Left => (cx < a.left + 2 && gy <= tall).then(|| (a.left - t.right).max(0) as f32 + 3.0 * gy),
    }
}

/// "set Username to …" with an unnamed field: a static label read verbatim
/// (whole-name match only) and the eligible element right next to it.
fn by_label(idx: &Index, name: &[String], kind: Kind, want: Want) -> Found {
    let Some(anchor) = anchor_group(idx, name, Kind::Any, SCORE_SQUASHED, true) else { return Found::No };
    let toggle_roles = ["CheckBox", "RadioButton", "Button"];
    let eligible = |i: usize| {
        let n = idx.cands[i].node;
        want.accepts(n)
            && !n.rect.is_empty()
            && (if kind.specific() { kind.has(&n.role) } else { want != Want::Toggle || toggle_roles.contains(&n.role.as_str()) })
    };
    nearest(idx, &anchor, Dir::Next, &eligible)
}

const ORDINALS: &[(&str, i32)] = &[
    ("first", 1), ("1st", 1), ("second", 2), ("2nd", 2), ("third", 3), ("3rd", 3), ("fourth", 4), ("4th", 4), ("fifth", 5), ("5th", 5),
    ("sixth", 6), ("6th", 6), ("seventh", 7), ("7th", 7), ("eighth", 8), ("8th", 8), ("ninth", 9), ("9th", 9), ("tenth", 10), ("10th", 10),
    ("last", -1), ("penultimate", -2), ("primo", 1), ("prima", 1), ("secondo", 2), ("seconda", 2), ("terzo", 3), ("terza", 3), ("quarto", 4),
    ("quarta", 4), ("quinto", 5), ("quinta", 5), ("sesto", 6), ("sesta", 6), ("settimo", 7), ("settima", 7), ("ottavo", 8), ("ottava", 8),
    ("nono", 9), ("nona", 9), ("decimo", 10), ("decima", 10), ("ultimo", -1), ("ultima", -1), ("penultimo", -2), ("penultima", -2),
];

/// "second tab" -> (2, ["tab"]); "last link" -> (-1, ["link"]).
fn split_ordinal(ws: &[String]) -> Option<(i32, Vec<String>)> {
    for pat in [&["second", "to", "last"][..], &["next", "to", "last"], &["second", "last"]] {
        if ws.len() > pat.len() && starts_with(ws, pat) {
            return Some((-2, ws[pat.len()..].to_vec()));
        }
    }
    let n = ORDINALS.iter().find(|(w, _)| ws[0] == *w)?.1;
    (ws.len() > 1).then(|| (n, ws[1..].to_vec()))
}

/// The n-th element of an explicit role, in reading order, when those
/// elements form one row or one column (otherwise "the second button" has
/// no single meaning).
fn ordinal(idx: &Index, n: i32, rest: &[String], want: Want) -> Found {
    const MAX_ELEMENTS: usize = 60;
    let (kind, name) = split_role_in(rest, true);
    if !kind.specific() {
        return Found::No;
    }
    let q = (!name.is_empty()).then(|| Query::new(&name));
    let mut els: Vec<usize> = (0..idx.cands.len())
        .filter(|&i| {
            let c = &idx.cands[i];
            kind.has(&c.node.role)
                && want.accepts(c.node)
                && !c.node.rect.is_empty()
                && q.as_ref().is_none_or(|q| name_score(q, idx, i) >= ACT_MIN)
        })
        .collect();
    if els.is_empty() || els.len() > MAX_ELEMENTS {
        return Found::No;
    }
    // A tab inside a tab: nested duplicates make the count meaningless.
    for (k, &a) in els.iter().enumerate() {
        if els[k + 1..].iter().any(|&b| idx.related(a, b)) {
            return Found::No;
        }
    }
    let rects: Vec<Rect> = els.iter().map(|&i| idx.rect(i)).collect();
    let one_row = rects.iter().map(|r| r.bottom).min() > rects.iter().map(|r| r.top).max();
    let one_col = rects.iter().map(|r| r.right).min() > rects.iter().map(|r| r.left).max();
    if one_row {
        els.sort_by_key(|&i| idx.rect(i).left);
    } else if one_col {
        els.sort_by_key(|&i| idx.rect(i).top);
    } else {
        return Found::No;
    }
    let pos = if n > 0 { n as usize - 1 } else { els.len().wrapping_sub(n.unsigned_abs() as usize) };
    match els.get(pos) {
        Some(&i) => refuse_check(idx, i),
        None => Found::No,
    }
}

/// The on/off state of a check box, radio button or switch, when the backend
/// reports it in `value` ("on"/"off", "1"/"0", "true"/"false",
/// "checked"/"unchecked"). Never for text fields, whose value is their text.
fn toggle_state(n: &UiNode) -> Option<bool> {
    if n.editable {
        return None;
    }
    match n.value.trim().to_lowercase().as_str() {
        "on" | "1" | "true" | "checked" | "selected" => Some(true),
        "off" | "0" | "false" | "unchecked" | "not selected" => Some(false),
        _ => None,
    }
}

const TURN_ON: &[&[&str]] =
    &[&["turn", "on"], &["switch", "on"], &["enable"], &["check"], &["tick"], &["activate"], &["attiva"], &["accendi"], &["abilita"], &["spunta"]];
const TURN_OFF: &[&[&str]] = &[
    &["turn", "off"], &["switch", "off"], &["disable"], &["uncheck"], &["untick"], &["deactivate"], &["disattiva"], &["spegni"], &["disabilita"],
    &["deseleziona"], &["togli", "la", "spunta", "a"], &["togli", "la", "spunta", "da"], &["togli", "la", "spunta"],
];

/// "turn on wifi" / "turn wifi on" / "disattiva il wi-fi" -> (on?, object).
fn split_toggle(words: &[String]) -> Option<(bool, Vec<String>)> {
    let mut best: Option<(usize, bool)> = None;
    for (table, on) in [(TURN_ON, true), (TURN_OFF, false)] {
        for pat in table {
            if words.len() > pat.len() && starts_with(words, pat) && best.is_none_or(|(l, _)| pat.len() > l) {
                best = Some((pat.len(), on));
            }
        }
    }
    if let Some((l, on)) = best {
        return Some((on, words[l..].to_vec()));
    }
    // "turn wifi off"
    if words.len() > 2 && matches!(words[0].as_str(), "turn" | "switch") {
        let on = match words[words.len() - 1].as_str() {
            "on" => true,
            "off" => false,
            _ => return None,
        };
        return Some((on, words[1..words.len() - 1].to_vec()));
    }
    None
}

/// Click a toggle whose state differs from the one asked for. Already in that
/// state: say so instead of clicking (a click would flip it back). State
/// unknown: `None` (the model looks).
fn toggle_one(idx: &Index, words: &[String]) -> Option<(Verb, Action, String)> {
    let (on, object) = split_toggle(words)?;
    let Found::Yes(i) = find_target(idx, &object, Want::Toggle) else { return None };
    let node = idx.cands[i].node;
    let state = toggle_state(node)?;
    if node.role == "RadioButton" && !on {
        return None; // a click never turns a radio button off
    }
    let what = if on { "on" } else { "off" };
    if state == on {
        let shown = non_empty(&node.name).unwrap_or_else(|| "It".into());
        return Some((Verb::Click, Action::Say(format!("{shown} is already {what}.")), format!("{} already {what} (nothing to do)", crate::ui::label(node))));
    }
    Some((Verb::Click, Action::Click(target_of(node)), format!("turn {what} {}", crate::ui::label(node))))
}

/// Verb and the words that may separate the field from the text.
const SET_FORMS: &[(&[&str], &[&str])] = &[
    (&["set"], &["to", "as"]),
    (&["change"], &["to"]),
    (&["fill", "in"], &["with"]),
    (&["fill"], &["with"]),
    (&["imposta"], &["a", "su", "come"]),
    (&["compila"], &["con"]),
];

/// "set the email to ada@example.com", "fill in name with Ada", "imposta il
/// nome a Mario": replace a text field's value. The text keeps its original
/// casing and punctuation. Never secret fields; exactly one way to read the
/// sentence ("set name to Ada to Bob" has one field, "name").
fn set_one(text: &str, cx: &Ctx) -> Option<(Verb, Action, String)> {
    let all = words_of(text);
    let words = strip_filler_words(all.clone());
    let (verb, connectors) = SET_FORMS.iter().filter(|(v, _)| starts_with(&words, v)).max_by_key(|(v, _)| v.len())?;
    let lead = (0..=all.len() - words.len()).find(|&o| all[o..o + words.len()] == words[..])?;
    let raw: Vec<&str> = text.split_whitespace().filter(|w| !normalize_word(w).is_empty()).collect();
    if raw.len() != all.len() {
        return None;
    }
    let idx = cx.idx();
    let mut found = None;
    for p in verb.len() + 1..words.len().saturating_sub(1) {
        if !connectors.contains(&words[p].as_str()) {
            continue;
        }
        match find_target(idx, &words[verb.len()..p], Want::Field) {
            Found::Yes(i) if found.is_none() => found = Some((i, p)),
            Found::Yes(_) | Found::Refused => return None,
            Found::No => {}
        }
    }
    let (i, p) = found?;
    let value = raw[lead + p + 1..lead + words.len()].join(" ");
    let value = value.trim_end_matches(['.', '!', '?']).trim_matches(['"', '\'', '“', '”']).trim().to_string();
    if value.is_empty() || describes_text(&value) {
        return None;
    }
    let node = idx.cands[i].node;
    let summary = format!("set {} to \"{value}\"", crate::ui::label(node));
    Some((Verb::Click, Action::Set { target: target_of(node), text: value }, summary))
}
/// "go to example.com", "open github.com/rust-lang/rust", "vai su wikipedia.org":
/// set the browser's address bar to the URL and press Enter. Only when the
/// whole utterance is a navigation verb plus one URL-like word, and the
/// screen has a Chromium address bar.
fn url_plan(utterance: &str, snap: &Snapshot) -> Option<Plan> {
    const VERBS: &[&[&str]] = &[
        &["go", "to"], &["open"], &["visit"], &["navigate", "to"], &["load"], &["vai", "su"], &["vai", "a"], &["apri"], &["visita"],
    ];
    let words = strip_fillers(utterance);
    let verb = VERBS.iter().find(|v| words.len() == v.len() + 1 && words.iter().take(v.len()).map(String::as_str).eq(v.iter().copied()))?;
    let wanted = &words[verb.len()];
    // The URL as written (case kept), not the normalized word.
    let url = utterance
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | '!' | '?')).trim_end_matches('.'))
        .find(|w| normalize_word(w) == *wanted)?;
    if !looks_like_url(url) {
        return None;
    }
    let bar = find_node(&snap.root, &|n| n.editable && n.enabled && !n.secret && norm_name(&n.name) == "address and search bar")?;
    let t = Target { id: Some(bar.id), name: non_empty(&bar.name), role: None };
    Some(Plan { actions: vec![Action::Set { target: t, text: url.to_string() }, Action::Key(vec!["enter".into()])], summary: format!("go to {url} (address bar)") })
}

/// "scroll down", "scroll up a little bit", "scroll down a lot", "scorri giù
/// un po'": the mouse wheel in the middle of the page (the largest web
/// document; else the window). The point is in the window's own pixels
/// (`Snapshot::root`'s rect at 1:1: the engine gives the action a frame of
/// it). Only these words: "scroll to the comments" goes to the model.
fn scroll_plan(utterance: &str, snap: &Snapshot) -> Option<Plan> {
    const ALLOWED: &[&str] = &[
        "down", "up", "a", "little", "bit", "lot", "more", "further", "some", "much", "the", "page", "giu", "giù", "su", "un", "po", "poco", "pochino", "di", "più",
        "piu", "tanto", "ancora",
    ];
    let words = strip_fillers(utterance);
    let (first, rest) = words.split_first()?;
    if !matches!(first.as_str(), "scroll" | "scorri") || !rest.iter().all(|w| ALLOWED.contains(&w.as_str())) {
        return None;
    }
    let has = |ws: &[&str]| rest.iter().any(|w| ws.contains(&w.as_str()));
    let up = has(&["up", "su"]);
    let notches = if has(&["lot", "much", "tanto"]) {
        10
    } else if has(&["little", "bit", "po", "poco", "pochino"]) {
        3
    } else {
        5
    };
    let win = snap.root.rect;
    if win.is_empty() {
        return None;
    }
    fn largest_document(n: &UiNode, best: &mut Option<crate::ui::Rect>) {
        let area = |r: &crate::ui::Rect| (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
        if n.role == "Document" && !n.rect.is_empty() && best.as_ref().is_none_or(|b| area(&n.rect) > area(b)) {
            *best = Some(n.rect);
        }
        n.children.iter().for_each(|c| largest_document(c, best));
    }
    let mut doc = None;
    largest_document(&snap.root, &mut doc);
    let (cx, cy) = doc.unwrap_or(win).center();
    let (x, y) = ((cx - win.left) as f32, (cy - win.top) as f32);
    let dir = if up { "up" } else { "down" };
    Some(Plan { actions: vec![Action::Scroll(x, y, if up { notches } else { -notches })], summary: format!("scroll {dir} {notches} notches at ({cx}, {cy})") })
}

/// A host with a dot and a real-looking top-level domain, optional scheme
/// and path: "example.com", "https://github.com/rust-lang/rust". Not file
/// names ("notes.txt").
fn looks_like_url(s: &str) -> bool {
    const FILE_EXTS: &[&str] = &[
        "txt", "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "png", "jpg", "jpeg", "gif", "zip", "exe", "md", "csv", "json", "html", "htm", "mp3", "mp4", "mov",
    ];
    let lower = s.to_lowercase();
    let rest = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://")).unwrap_or(&lower);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let labels: Vec<&str> = host.split('.').collect();
    let Some(tld) = labels.last() else { return false };
    labels.len() >= 2
        && labels.iter().all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        && (2..=24).contains(&tld.len())
        && tld.chars().all(|c| c.is_ascii_alphabetic())
        && !FILE_EXTS.contains(tld)
}

fn find_node<'a>(n: &'a UiNode, pred: &dyn Fn(&UiNode) -> bool) -> Option<&'a UiNode> {
    if pred(n) {
        return Some(n);
    }
    n.children.iter().find_map(|c| find_node(c, pred))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum CalcOp {
    Add,
    Sub,
    Mul,
    Div,
}

/// What a spoken calculation asks for.
enum Calc {
    Binary(String, CalcOp, String),
    /// A number, then a one-operand button ("square root").
    Unary(String, &'static [&'static str]),
}

/// "add 15 and 27", "what is 250 divided by 5", "compute 12 times 7",
/// "take the square root of 144", "9 squared": press the calculator's buttons.
/// Only when every button needed is on screen (so only in a calculator).
fn calc_plan(utterance: &str, snap: &Snapshot) -> Option<Plan> {
    // Own tokens: operators like "+" and decimals like "2.5" must survive.
    let tokens: Vec<String> = utterance
        .to_lowercase()
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| matches!(c, '?' | '!' | ',' | '"')).trim_end_matches('.').to_string())
        .filter(|w| !w.is_empty())
        .collect();
    let mut w = strip_filler_words(tokens);
    const OPENERS: &[&[&str]] = &[
        &["what", "is"], &["what's"], &["whats"], &["compute"], &["calculate"], &["work", "out"], &["calcola"], &["quanto", "fa"], &["quanto", "è"], &["take"], &["the"],
    ];
    loop {
        let before = w.len();
        for o in OPENERS {
            if w.len() > o.len() && w.iter().take(o.len()).map(String::as_str).eq(o.iter().copied()) {
                w.drain(..o.len());
            }
        }
        if w.len() == before {
            break;
        }
    }
    let s: Vec<&str> = w.iter().map(String::as_str).collect();
    let calc = match s.as_slice() {
        ["add", a, "and" | "to", b] => Calc::Binary(number(a)?, CalcOp::Add, number(b)?),
        ["subtract", a, "from", b] => Calc::Binary(number(b)?, CalcOp::Sub, number(a)?),
        ["multiply", a, "by" | "and" | "times", b] => Calc::Binary(number(a)?, CalcOp::Mul, number(b)?),
        ["divide", a, "by", b] => Calc::Binary(number(a)?, CalcOp::Div, number(b)?),
        ["square", "root", "of", a] | ["radice", "quadrata", "di", a] => Calc::Unary(number(a)?, &["square root"]),
        [a, "squared"] | ["square", "of", a] => Calc::Unary(number(a)?, &["square"]),
        [a, op @ .., b] if !op.is_empty() && op.len() <= 2 => Calc::Binary(number(a)?, calc_op(op)?, number(b)?),
        _ => return None,
    };
    let mut buttons: Vec<&UiNode> = vec![calc_button(snap, &["clear", "all clear", "ac"])?];
    let summary = match &calc {
        Calc::Binary(a, op, b) => {
            push_digits(snap, a, &mut buttons)?;
            let (names, sign): (&[&str], &str) = match op {
                CalcOp::Add => (&["plus", "add"], "+"),
                CalcOp::Sub => (&["minus", "subtract"], "-"),
                CalcOp::Mul => (&["multiply by", "multiply"], "×"),
                CalcOp::Div => (&["divide by", "divide"], "÷"),
            };
            buttons.push(calc_button(snap, names)?);
            push_digits(snap, b, &mut buttons)?;
            buttons.push(calc_button(snap, &["equals", "equal"])?);
            format!("calculate {a} {sign} {b}")
        }
        Calc::Unary(a, names) => {
            push_digits(snap, a, &mut buttons)?;
            buttons.push(calc_button(snap, names)?);
            format!("calculate {} of {a}", names[0])
        }
    };
    let actions = buttons.iter().map(|n| Action::Click(Target { id: Some(n.id), name: non_empty(&n.name), role: None })).collect();
    Some(Plan { actions, summary })
}

fn calc_op(t: &[&str]) -> Option<CalcOp> {
    Some(match t {
        ["plus"] | ["+"] | ["più"] => CalcOp::Add,
        ["minus"] | ["-"] | ["meno"] => CalcOp::Sub,
        ["times"] | ["x"] | ["×"] | ["*"] | ["multiplied", "by"] | ["per"] => CalcOp::Mul,
        ["divided", "by"] | ["over"] | ["/"] | ["÷"] | ["diviso"] | ["diviso", "per"] => CalcOp::Div,
        _ => return None,
    })
}

/// The buttons for each digit (and decimal point) of `n`.
fn push_digits<'a>(snap: &'a Snapshot, n: &str, buttons: &mut Vec<&'a UiNode>) -> Option<()> {
    for c in n.chars() {
        let b = if c == '.' {
            calc_button(snap, &["decimal separator", "decimal", "point"])?
        } else {
            let (digit, word) = DIGITS.iter().find(|(d, _)| d.starts_with(c))?;
            calc_button(snap, &[digit, word])?
        };
        buttons.push(b);
    }
    Some(())
}

/// "42", "2.5" or a digit word ("seven") as digits.
fn number(t: &str) -> Option<String> {
    if let Some((d, _)) = DIGITS.iter().find(|(_, w)| *w == t) {
        return Some(d.to_string());
    }
    let dots = t.chars().filter(|c| *c == '.').count();
    let ok = !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '.') && dots <= 1 && !t.starts_with('.') && !t.ends_with('.');
    ok.then(|| t.to_string())
}

/// The button named by the first of `names` that exactly one interactive
/// element has.
fn calc_button<'a>(snap: &'a Snapshot, names: &[&str]) -> Option<&'a UiNode> {
    let mut nodes = Vec::new();
    fn walk<'a>(n: &'a UiNode, out: &mut Vec<&'a UiNode>) {
        if interactive(n) {
            out.push(n);
        }
        n.children.iter().for_each(|c| walk(c, out));
    }
    walk(&snap.root, &mut nodes);
    names.iter().find_map(|name| {
        let hits: Vec<&&UiNode> = nodes.iter().filter(|n| norm_name(&n.name) == *name).collect();
        (hits.len() == 1).then(|| *hits[0])
    })
}
fn key_name(object: &str) -> Option<Vec<&'static str>> {
    Some(match object {
        "enter" | "return" | "invio" | "the enter key" => vec!["enter"],
        "escape" | "esc" => vec!["esc"],
        "tab" => vec!["tab"],
        "backspace" => vec!["backspace"],
        "delete" | "canc" => vec!["delete"],
        "space" | "spacebar" | "spazio" | "barra spaziatrice" => vec!["space"],
        "up" | "up arrow" | "freccia su" => vec!["up"],
        "down" | "down arrow" | "freccia giù" | "freccia giu" => vec!["down"],
        "left" | "left arrow" | "freccia sinistra" => vec!["left"],
        "right" | "right arrow" | "freccia destra" => vec!["right"],
        "page down" | "pagina giù" | "pagina giu" => vec!["pagedown"],
        "page up" | "pagina su" => vec!["pageup"],
        "home" => vec!["home"],
        "end" => vec!["end"],
        "f5" => vec!["f5"],
        _ => return None,
    })
}

fn shortcut(phrase: &str) -> Option<Vec<&'static str>> {
    Some(match phrase {
        "go back" | "back" | "torna indietro" | "indietro" | "vai indietro" => vec!["alt", "left"],
        "go forward" | "forward" | "vai avanti" | "avanti" => vec!["alt", "right"],
        "scroll down" | "scorri giù" | "scorri giu" | "scendi" | "page down" => vec!["pagedown"],
        "scroll up" | "scorri su" | "sali" | "page up" => vec!["pageup"],
        "undo" | "annulla" => vec!["ctrl", "z"],
        "redo" | "ripeti" | "ripristina" => vec!["ctrl", "y"],
        "copy" | "copia" => vec!["ctrl", "c"],
        "paste" | "incolla" => vec!["ctrl", "v"],
        "cut" | "taglia" => vec!["ctrl", "x"],
        "select all" | "seleziona tutto" => vec!["ctrl", "a"],
        "save" | "salva" => vec!["ctrl", "s"],
        "new tab" | "nuova scheda" => vec!["ctrl", "t"],
        "close tab" | "chiudi scheda" => vec!["ctrl", "w"],
        "refresh" | "reload" | "aggiorna" | "ricarica" => vec!["f5"],
        "find" | "search" | "cerca" | "trova" => vec!["ctrl", "f"],
        _ => return None,
    })
}

fn focused_editable(n: &UiNode) -> Option<&UiNode> {
    if n.focused && n.editable && !n.secret {
        return Some(n);
    }
    n.children.iter().find_map(focused_editable)
}

/// The last `count` normalized words of the utterance, in their original form
/// (casing and inner punctuation kept, trailing sentence punctuation dropped).
fn original_tail(text: &str, count: usize) -> Option<String> {
    let raw: Vec<&str> = text.split_whitespace().collect();
    let mut kept: Vec<&str> = raw.iter().copied().filter(|w| !normalize_word(w).is_empty()).collect();
    // drop trailing fillers that strip_fillers removed
    while kept.len() > count {
        let last = normalize_word(kept[kept.len() - 1]);
        if ["please", "grazie", "thanks"].contains(&last.as_str()) {
            kept.pop();
        } else {
            break;
        }
    }
    if kept.len() < count {
        return None;
    }
    let tail = kept[kept.len() - count..].join(" ");
    Some(tail.trim_end_matches(['.', '!', '?']).to_string())
}

fn non_empty(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Text to type that describes what to write instead of being it.
fn describes_text(object: &str) -> bool {
    const CUES: &[&str] = &[
        "per line", "per row", "on separate lines", "each on", "a list of", "the numbers", "numbers from", "the alphabet", "the letters",
        "uno per riga", "una per riga", "per riga", "i numeri", "numeri da", "l'alfabeto", "una lista di", "un elenco di",
    ];
    let o = format!(" {} ", object.to_lowercase());
    if CUES.iter().any(|c| o.contains(c)) {
        return true;
    }
    // "a haiku about the sea", "a polite note saying I'll be late", "una
    // poesia sul mare": a piece to compose ("she kept saying no" is text).
    const COMPOSE: &[&str] = &[
        " about ", " on the topic ", " saying ", " that says ", " which says ", " telling ", " asking ", " explaining ", " sul ", " sulla ",
        " su ", " dicendo ", " che dice ", " per dire ",
    ];
    // "7 in the empty cell right of the 6", "hello into the search box": where
    // to type it, which the model has to work out.
    if [" in the ", " into the ", " in cell ", " nella ", " nel ", " in row "].iter().any(|c| o.contains(c)) {
        return true;
    }
    let starts_a = ["a ", "an ", "un ", "una ", "uno "].iter().any(|a| o.trim_start().starts_with(a));
    if starts_a && COMPOSE.iter().any(|c| o.contains(c)) {
        return true;
    }
    // "from 1 to 300" / "da 1 a 10": a range to fill in.
    let w: Vec<&str> = o.split(|c: char| c.is_whitespace() || c == ',').filter(|s| !s.is_empty()).collect();
    w.windows(4).any(|x| matches!(x[0], "from" | "da") && x[1].parse::<f64>().is_ok() && matches!(x[2], "to" | "a" | "through") && x[3].parse::<f64>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: usize, role: &str, name: &str, children: Vec<UiNode>) -> UiNode {
        UiNode {
            id,
            role: role.into(),
            name: name.into(),
            enabled: true,
            actionable: role == "Button" || role == "ListItem",
            editable: role == "Edit",
            children,
            ..Default::default()
        }
    }

    fn snap() -> Snapshot {
        let mut search = node(9, "Edit", "Search", vec![]);
        search.focused = true;
        Snapshot {
            window_title: "Test".into(),
            root: node(
                0,
                "Window",
                "Test",
                vec![
                    node(1, "Button", "Seven", vec![]),
                    node(2, "Button", "Eight", vec![]),
                    node(3, "Button", "Equals", vec![]),
                    node(4, "Button", "Clear entry", vec![]),
                    node(5, "Button", "Clear", vec![]),
                    node(6, "ListItem", "Bluetooth & devices", vec![]),
                    node(7, "Button", "Save", vec![]),
                    node(8, "Text", "Display is 0", vec![]),
                    search,
                ],
            ),
            node_count: 10,
        }
    }

    fn ids(p: &Plan) -> Vec<String> {
        p.actions
            .iter()
            .map(|a| match a {
                Action::Click(t) => format!("click#{}", t.id.unwrap()),
                Action::DoubleClick(t) => format!("dbl#{}", t.id.unwrap()),
                Action::RightClick(t) => format!("right#{}", t.id.unwrap()),
                Action::Type { target, text } => format!("type#{}:{text}", target.id.unwrap()),
                Action::Key(k) => format!("key:{}", k.join("+")),
                other => format!("{other:?}"),
            })
            .collect()
    }

    fn ok(u: &str) -> Vec<String> {
        ids(&plan(u, &snap()).unwrap_or_else(|| panic!("no plan for {u:?}")))
    }

    #[test]
    fn a_description_of_the_text_goes_to_the_model() {
        assert!(plan("type the numbers from 1 to 300, one per line", &snap()).is_none());
        assert!(plan("type a list of five fruits", &snap()).is_none());
        assert!(plan("scrivi i numeri da 1 a 10, uno per riga", &snap()).is_none());
        assert_eq!(ok("type meet me at 5 to 6"), ["type#9:meet me at 5 to 6"]);
        assert!(plan("Type a polite note saying I will be ten minutes late.", &snap()).is_none());
        assert!(plan("type a reply telling him I agree", &snap()).is_none());
        assert!(plan("type a haiku about the sea", &snap()).is_none());
        assert!(plan("scrivi una poesia sul mare", &snap()).is_none());
        assert_eq!(ok("type I'm about to leave"), ["type#9:I'm about to leave"]);
        assert_eq!(ok("type she kept saying no"), ["type#9:she kept saying no"]);
        assert!(plan("write 7 in the empty cell just right of the 6 in the second row", &snap()).is_none());
        assert!(plan("type hello into the search box", &snap()).is_none());
    }

    #[test]
    fn write_something_to_compose_goes_to_the_model() {
        assert!(plan("write a shopping list with milk, eggs and bread, one per line", &snap()).is_none());
        assert!(plan("scrivi una mail a Marco", &snap()).is_none());
        assert_eq!(ok("write hello world"), ["type#9:hello world"]);
        assert_eq!(ok("type a quick note"), ["type#9:a quick note"]);
    }

    #[test]
    fn operator_words_match_either_calculator() {
        let mac = Snapshot {
            window_title: "Calculator".into(),
            root: node(0, "Window", "Calculator", vec![node(1, "Button", "9", vec![]), node(2, "Button", "Multiply", vec![]), node(3, "Button", "Equals", vec![]), node(4, "Button", "Add", vec![])]),
            node_count: 5,
        };
        let p = plan("press 9, times, 9, equals", &mac).expect("plan");
        assert_eq!(ids(&p), ["click#1", "click#2", "click#1", "click#3"]);
        assert_eq!(ids(&plan("plus", &mac).unwrap()), ["click#4"]);
        // Windows names still work.
        let win = Snapshot {
            window_title: "Calculator".into(),
            root: node(0, "Window", "Calculator", vec![node(1, "Button", "Multiply by", vec![]), node(2, "Button", "Plus", vec![])]),
            node_count: 3,
        };
        assert_eq!(ids(&plan("times", &win).unwrap()), ["click#1"]);
        assert_eq!(ids(&plan("add", &win).unwrap()), ["click#2"]);
    }

    #[test]
    fn clicks_by_name() {
        assert_eq!(ok("Press seven."), ["click#1"]);
        assert_eq!(ok("press 7"), ["click#1"]);
        assert_eq!(ok("Click the equals button"), ["click#3"]);
        assert_eq!(ok("equals"), ["click#3"]);
        assert_eq!(ok("Can you click Clear please?"), ["click#5"]); // exact beats prefix
        assert_eq!(ok("clear entry"), ["click#4"]);
        assert_eq!(ok("open bluetooth"), ["click#6"]); // unique word-prefix
        assert_eq!(ok("clicca su Bluetooth & devices"), ["click#6"]);
        assert_eq!(ok("double click seven"), ["dbl#1"]);
        assert_eq!(ok("save"), ["click#7"]); // the visible button wins over ctrl+s
    }

    #[test]
    fn sequences() {
        assert_eq!(ok("press 7, 8, then equals"), ["click#1", "click#2", "click#3"]);
        assert_eq!(ok("press seven and then eight"), ["click#1", "click#2"]);
        // All-or-nothing: Italian digit words don't match this English UI.
        assert!(plan("premi sette poi otto", &snap()).is_none());
    }

    #[test]
    fn keys_and_shortcuts() {
        assert_eq!(ok("press enter"), ["key:enter"]);
        assert_eq!(ok("invio"), ["key:enter"]);
        assert_eq!(ok("scroll down"), ["key:pagedown"]);
        assert_eq!(ok("torna indietro"), ["key:alt+left"]);
        assert_eq!(ok("Select all."), ["key:ctrl+a"]);
        assert_eq!(ok("undo"), ["key:ctrl+z"]);
    }

    #[test]
    fn typing_into_focused_field() {
        assert_eq!(ok("type Hello World"), ["type#9:Hello World"]);
        assert_eq!(ok("scrivi Ciao, come stai?"), ["type#9:Ciao, come stai"]);
    }

    #[test]
    fn falls_back_to_the_model() {
        let s = snap();
        for u in [
            "compute seven times eight",
            "open the Bluetooth and devices page and turn it off",
            "press nine", // no such element
            "click cl",   // too short/ambiguous
            "what is on the screen",
            "",
        ] {
            assert!(plan(u, &s).is_none(), "should not plan {u:?}");
        }
    }

    fn el(id: usize, role: &str, name: &str) -> UiNode {
        let mut n = node(id, role, name, vec![]);
        n.actionable = role != "Edit" && role != "Text";
        n
    }

    fn chrome() -> Snapshot {
        Snapshot {
            window_title: "New Tab - Google Chrome".into(),
            root: node(0, "Window", "New Tab - Google Chrome", vec![el(13, "Button", "Back"), el(17, "Edit", "Address and search bar"), el(28, "Button", "Gabriele")]),
            node_count: 4,
        }
    }

    #[test]
    fn scrolling_uses_the_wheel_in_the_page() {
        let mut s = chrome();
        let rect = |left, top, right, bottom| crate::ui::Rect { left, top, right, bottom };
        s.root.rect = rect(100, 50, 1100, 850);
        let mut page = node(40, "Document", "YouTube", vec![]);
        page.rect = rect(100, 150, 1100, 850);
        s.root.children.push(page);
        let one = |u: &str| plan(u, &s).map(|p| p.actions).unwrap_or_else(|| panic!("no plan for {u:?}"));
        // The page's middle (600, 500), in the window's pixels.
        assert_eq!(one("OK, can you scroll down a little bit?"), [Action::Scroll(500.0, 450.0, -3)]);
        assert_eq!(one("scroll down"), [Action::Scroll(500.0, 450.0, -5)]);
        assert_eq!(one("scroll up a lot"), [Action::Scroll(500.0, 450.0, 10)]);
        assert_eq!(one("scorri giù un po'"), [Action::Scroll(500.0, 450.0, -3)]);
        for u in ["scroll to the comments", "scroll down and click the first video", "scrolling"] {
            assert!(plan(u, &s).is_none_or(|p| !matches!(p.actions[..], [Action::Scroll(..)])), "should not scroll for {u:?}");
        }
    }

    fn win_calc() -> Snapshot {
        let names = [
            "Clear entry", "Clear", "Square", "Square root", "Divide by", "Multiply by", "Minus", "Plus", "Equals", "Zero", "One", "Two", "Three", "Four",
            "Five", "Six", "Seven", "Eight", "Nine", "Decimal separator",
        ];
        let kids = names.iter().enumerate().map(|(i, n)| el(100 + i, "Button", n)).collect();
        Snapshot { window_title: "Calculator".into(), root: node(0, "Window", "Calculator", kids), node_count: names.len() + 1 }
    }

    fn explorer() -> Snapshot {
        Snapshot {
            window_title: "Documents - File Explorer".into(),
            root: node(
                0,
                "Window",
                "Documents - File Explorer",
                vec![
                    el(17, "TreeItem", "Downloads (pinned)"),
                    el(18, "TreeItem", "Documents (pinned)"),
                    el(23, "TreeItem", "This PC"),
                    el(61, "Edit", "Address Bar"),
                    el(62, "SplitButton", "Documents"),
                    el(65, "SplitButton", "Documents"),
                ],
            ),
            node_count: 7,
        }
    }

    fn names(p: &Plan, s: &Snapshot) -> Vec<String> {
        p.actions
            .iter()
            .map(|a| match a {
                Action::Click(t) => s.find(t.id.unwrap()).unwrap().name.clone(),
                Action::Set { target, text } => format!("set#{}:{text}", target.id.unwrap()),
                Action::Key(k) => format!("key:{}", k.join("+")),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn urls_go_through_the_address_bar() {
        let s = chrome();
        let go = |u: &str| names(&plan(u, &s).unwrap_or_else(|| panic!("no plan for {u:?}")), &s);
        assert_eq!(go("go to example.com"), ["set#17:example.com", "key:enter"]);
        assert_eq!(go("Open github.com/rust-lang/rust"), ["set#17:github.com/rust-lang/rust", "key:enter"]);
        assert_eq!(go("can you go to https://en.wikipedia.org/wiki/Rust please"), ["set#17:https://en.wikipedia.org/wiki/Rust", "key:enter"]);
        assert_eq!(go("vai su Wikipedia.org."), ["set#17:Wikipedia.org", "key:enter"]);
        for u in ["open notes.txt", "go to the settings", "open example", "look up example.com on google", "go to e.g"] {
            assert!(plan(u, &s).is_none(), "should not plan {u:?}");
        }
        // No browser address bar (File Explorer has "Address Bar"): the model decides.
        assert!(plan("go to example.com", &explorer()).is_none());
    }

    #[test]
    fn spoken_calculations_press_the_buttons() {
        let s = win_calc();
        let calc = |u: &str| names(&plan(u, &s).unwrap_or_else(|| panic!("no plan for {u:?}")), &s);
        assert_eq!(calc("add 15 and 27"), ["Clear", "One", "Five", "Plus", "Two", "Seven", "Equals"]);
        assert_eq!(calc("compute 12 times 7"), ["Clear", "One", "Two", "Multiply by", "Seven", "Equals"]);
        assert_eq!(calc("What is 250 divided by 5?"), ["Clear", "Two", "Five", "Zero", "Divide by", "Five", "Equals"]);
        assert_eq!(calc("take the square root of 144"), ["Clear", "One", "Four", "Four", "Square root"]);
        assert_eq!(calc("subtract 3 from 10"), ["Clear", "One", "Zero", "Minus", "Three", "Equals"]);
        assert_eq!(calc("2.5 + 1"), ["Clear", "Two", "Decimal separator", "Five", "Plus", "One", "Equals"]);
        assert_eq!(calc("nine times nine"), ["Clear", "Nine", "Multiply by", "Nine", "Equals"]);
        assert_eq!(calc("9 squared"), ["Clear", "Nine", "Square"]);
        for u in ["add 15 and 27 and 3", "compute the average of 4 and 6", "what is the time", "12 to the power of 3", "add milk and eggs"] {
            assert!(plan(u, &s).is_none(), "should not plan {u:?}");
        }
        // Not a calculator on screen: the model decides.
        assert!(plan("add 15 and 27", &chrome()).is_none());
        // macOS Calculator: "All Clear", "Add", "Multiply", "Equals", digits as "1".
        let mac_names = ["All Clear", "Add", "Multiply", "Equals", "1", "2", "5", "7"];
        let mac = Snapshot {
            window_title: "Calculator".into(),
            root: node(0, "Window", "Calculator", mac_names.iter().enumerate().map(|(i, n)| el(i + 1, "Button", n)).collect()),
            node_count: 9,
        };
        assert_eq!(names(&plan("12 times 7", &mac).unwrap(), &mac), ["All Clear", "1", "2", "Multiply", "7", "Equals"]);
        assert!(plan("12 divided by 7", &mac).is_none()); // no divide button on this screen
    }

    #[test]
    fn folders_by_name() {
        let s = explorer();
        let go = |u: &str| names(&plan(u, &s).unwrap_or_else(|| panic!("no plan for {u:?}")), &s);
        assert_eq!(go("open the Downloads folder"), ["Downloads (pinned)"]);
        assert_eq!(go("go to my Documents"), ["Documents (pinned)"]);
        assert_eq!(go("vai in Downloads"), ["Downloads (pinned)"]);
        assert_eq!(go("open this pc"), ["This PC"]);
    }

    // ── Scored matching, ordinals, spatial phrases, toggles, set ────────────

    fn at(mut n: UiNode, l: i32, t: i32, r: i32, b: i32) -> UiNode {
        n.rect = crate::ui::Rect { left: l, top: t, right: r, bottom: b };
        n
    }

    fn valued(mut n: UiNode, v: &str) -> UiNode {
        n.value = v.into();
        n
    }

    fn window(title: &str, kids: Vec<UiNode>) -> Snapshot {
        let mut root = node(0, "Window", title, kids);
        root.rect = crate::ui::Rect { left: 0, top: 0, right: 1000, bottom: 800 };
        fn count(n: &UiNode) -> usize {
            1 + n.children.iter().map(count).sum::<usize>()
        }
        let node_count = count(&root);
        Snapshot { window_title: title.into(), root, node_count }
    }

    /// Every action as text: `click#5`, `set#2:Ada`, `key:enter`, `say:…`.
    fn acts(p: &Plan) -> Vec<String> {
        p.actions
            .iter()
            .map(|a| match a {
                Action::Click(t) => format!("click#{}", t.id.unwrap()),
                Action::Set { target, text } => format!("set#{}:{text}", target.id.unwrap()),
                Action::Key(k) => format!("key:{}", k.join("+")),
                Action::Say(s) => format!("say:{s}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    fn run(s: &Snapshot, u: &str) -> Vec<String> {
        acts(&plan(u, s).unwrap_or_else(|| panic!("no plan for {u:?}")))
    }

    fn none(s: &Snapshot, u: &str) {
        assert!(plan(u, s).is_none(), "should not plan {u:?}, got {:?}", plan(u, s).map(|p| p.summary));
    }

    /// A sign-in window with tabs, labelled fields, toggles and buttons.
    fn login() -> Snapshot {
        let mut password = el(4, "Edit", "Password");
        password.secret = true;
        let mut create = el(10, "Button", "Create account");
        create.enabled = false;
        window(
            "Sign in",
            vec![
                at(el(20, "TabItem", "General"), 20, 0, 100, 30),
                at(el(21, "TabItem", "Privacy"), 110, 0, 190, 30),
                at(el(22, "TabItem", "Advanced"), 200, 0, 280, 30),
                at(el(23, "TabItem", "Settings"), 290, 0, 370, 30),
                at(el(1, "Text", "Username"), 20, 50, 120, 70),
                at(el(2, "Edit", ""), 20, 75, 320, 105),
                at(el(3, "Text", "Password"), 20, 120, 120, 140),
                at(password, 20, 145, 320, 175),
                at(el(5, "CheckBox", ""), 20, 190, 40, 210),
                at(el(6, "Text", "Remember me"), 45, 190, 160, 210),
                at(el(7, "Button", "Sign in"), 20, 230, 120, 260),
                at(el(8, "Button", "Cancel"), 130, 230, 230, 260),
                at(create, 240, 230, 360, 260),
                at(el(9, "Hyperlink", "Forgot password?"), 20, 280, 200, 300),
                at(el(11, "Text", "Newsletter"), 20, 320, 120, 340),
                at(valued(el(12, "CheckBox", ""), "off"), 130, 320, 150, 340),
                at(valued(el(13, "CheckBox", "Dark mode"), "on"), 20, 360, 140, 380),
                at(valued(el(14, "CheckBox", "Wi-Fi"), "off"), 20, 390, 140, 410),
                at(el(15, "CheckBox", "Bluetooth"), 20, 420, 140, 440),
                at(valued(el(24, "RadioButton", "Public"), "on"), 20, 450, 140, 470),
                at(el(16, "Button", "Notifications"), 400, 50, 520, 80),
                at(el(17, "Edit", "Search"), 400, 90, 600, 120),
                at(el(18, "Button", "Search"), 610, 90, 680, 120),
                at(el(19, "Button", "Settings"), 400, 130, 500, 160),
            ],
        )
    }

    /// A dialog in two languages' worth of button names.
    fn dialog() -> Snapshot {
        window(
            "Dialog",
            vec![
                at(el(1, "Button", "OK"), 0, 0, 50, 20),
                at(el(2, "Button", "Cancel"), 60, 0, 110, 20),
                at(el(3, "Button", "Save"), 120, 0, 170, 20),
                at(el(4, "Button", "Save as…"), 180, 0, 230, 20),
                at(el(6, "Button", "Chiudi"), 240, 0, 290, 20),
                at(el(8, "Button", "Notifications"), 300, 0, 350, 20),
                at(el(9, "Hyperlink", "Privacy settings and more"), 0, 40, 200, 60),
                at(el(10, "Button", "Clone"), 360, 0, 410, 20),
                at(el(11, "Button", "Unblock"), 420, 0, 470, 20),
            ],
        )
    }

    /// Table rows with a Delete button each, and a column of links.
    fn invoices() -> Snapshot {
        let row = |id: usize, y: i32, label: &str| {
            let mut r = node(id, "DataItem", "", vec![at(el(id + 1, "Text", label), 20, y, 200, y + 30), at(el(id + 2, "Button", "Delete"), 220, y, 300, y + 30)]);
            r.rect = crate::ui::Rect { left: 10, top: y, right: 310, bottom: y + 30 };
            r
        };
        window(
            "Invoices",
            vec![
                row(10, 0, "Invoice 41"),
                row(20, 50, "Invoice 42"),
                row(30, 100, "Invoice 43"),
                at(el(40, "Hyperlink", "Home"), 500, 0, 560, 20),
                at(el(41, "Hyperlink", "Docs"), 500, 40, 550, 60),
                at(el(42, "Hyperlink", "Blog"), 500, 80, 550, 100),
            ],
        )
    }

    /// A web form: labels as static text above named fields.
    fn form() -> Snapshot {
        let mut locked = el(9, "Edit", "Locked");
        locked.enabled = false;
        window(
            "Wingsuit test form - Google Chrome",
            vec![
                at(el(100, "Edit", "Address and search bar"), 100, 10, 900, 40),
                at(el(1, "Text", "Name"), 40, 100, 90, 120),
                at(el(2, "Edit", "Name"), 40, 122, 520, 150),
                at(el(3, "Text", "Email"), 40, 160, 90, 180),
                at(el(4, "Edit", "Email"), 40, 182, 520, 210),
                at(el(5, "Text", "Reference"), 40, 220, 140, 240),
                at(el(6, "Edit", "Reference"), 40, 242, 520, 270),
                at(el(7, "Edit", "Confirm reference"), 40, 302, 520, 330),
                at(el(8, "Edit", "Message"), 40, 362, 520, 430),
                at(locked, 40, 450, 520, 480),
            ],
        )
    }

    #[test]
    fn whole_words_and_token_overlap() {
        assert_eq!(ok("devices"), ["click#6"]); // a whole word anywhere in "Bluetooth & devices"
        assert_eq!(ok("blue tooth and devices"), ["click#6"]); // split word, "and" for "&"
        assert_eq!(run(&chrome(), "click the address bar"), ["click#17"]); // "Address and search bar"
        assert_eq!(run(&explorer(), "open the download folder"), ["click#17"]); // singular for "Downloads"
        assert_eq!(run(&dialog(), "click notification"), ["click#8"]);
    }

    #[test]
    fn speech_to_text_slips() {
        let s = login();
        assert_eq!(run(&s, "click wifi"), ["click#14"]); // "Wi-Fi"
        assert_eq!(run(&s, "click wi fi"), ["click#14"]);
        assert_eq!(run(&s, "click blue tooth"), ["click#15"]);
        assert_eq!(run(&s, "click blutooth"), ["click#15"]); // one edit, long word
        assert_eq!(run(&dialog(), "open notifcations"), ["click#8"]);
        // Too far, or too short to guess: the model decides.
        none(&s, "click blootoof");
        none(&dialog(), "click unlock"); // "Unblock" is a different word
        let only_clone = window("x", vec![at(el(1, "Button", "Clone"), 0, 0, 50, 20)]);
        none(&only_clone, "close");
        // Safari: the only "Close" is the window's; it would close every tab.
        let browser = window("x", vec![at(el(1, "Button", "Close"), 0, 0, 20, 20), at(el(2, "TabItem", "Example"), 30, 0, 200, 20)]);
        for s in ["close the tab", "close this tab", "can you close the tab", "chiudi la scheda", "chiudi questa scheda"] {
            none(&browser, s);
        }
        assert_eq!(run(&browser, "close"), ["click#1"]);
    }

    #[test]
    fn english_and_italian_ui_words() {
        let s = dialog();
        assert_eq!(run(&s, "annulla"), ["click#2"]); // the Cancel button, not ctrl+z
        assert_eq!(run(&s, "premi ok"), ["click#1"]);
        assert_eq!(run(&s, "va bene"), ["click#1"]);
        assert_eq!(run(&s, "salva"), ["click#3"]);
        assert_eq!(run(&s, "salva con nome"), ["click#4"]);
        assert_eq!(run(&s, "close"), ["click#6"]); // "Chiudi", not "Clone"
        assert_eq!(run(&s, "click clone"), ["click#10"]);
        // Without a Cancel button, "annulla" is still undo.
        assert_eq!(run(&explorer(), "annulla"), ["key:ctrl+z"]);
    }

    #[test]
    fn similar_names_need_a_clear_winner() {
        let s = dialog();
        assert_eq!(run(&s, "save"), ["click#3"]);
        assert_eq!(run(&s, "save as"), ["click#4"]);
        none(&s, "save as copy"); // "copy" names neither button
        none(&s, "settings"); // one word lost in "Privacy settings and more"
        // Three identical buttons: no click (the Delete key, as before).
        assert_eq!(run(&invoices(), "click delete"), ["key:delete"]);
        none(&invoices(), "delete invoice");
        // Search box and Search button: only a role word decides.
        let l = login();
        assert_eq!(run(&l, "click the search box"), ["click#17"]);
        assert_eq!(run(&l, "click the search button"), ["click#18"]);
        assert_eq!(run(&l, "the settings tab"), ["click#23"]);
        assert_eq!(run(&l, "click the settings button"), ["click#19"]);
        none(&l, "settings");
    }

    #[test]
    fn disabled_and_secret_elements_are_refused() {
        let s = login();
        none(&s, "click create account");
        none(&s, "create account");
        none(&s, "click create acount"); // not swapped for a lesser match either
        none(&s, "click password");
        none(&s, "set password to hunter2");
        none(&s, "set the password field to hunter2");
        none(&form(), "set locked to x");
    }

    #[test]
    fn ordinals_by_role_in_reading_order() {
        let s = login();
        assert_eq!(run(&s, "click the second tab"), ["click#21"]);
        assert_eq!(run(&s, "first tab"), ["click#20"]);
        assert_eq!(run(&s, "open the third tab"), ["click#22"]);
        assert_eq!(run(&s, "l'ultima scheda"), ["click#23"]);
        assert_eq!(run(&s, "seleziona la seconda scheda"), ["click#21"]);
        assert_eq!(run(&s, "the second to last tab"), ["click#22"]);
        let i = invoices();
        assert_eq!(run(&i, "the second link"), ["click#41"]); // a column
        assert_eq!(run(&i, "click the last link"), ["click#42"]);
        assert_eq!(run(&i, "il primo link"), ["click#40"]);
        none(&s, "the fifth tab"); // only four
        none(&s, "click the third button"); // buttons in no single row or column
        none(&s, "the second"); // no role
        none(&s, "click the second one");
        none(&s, "click the button");
    }

    #[test]
    fn spatial_phrases_pick_the_nearest_of_a_role() {
        let s = login();
        assert_eq!(run(&s, "click the checkbox next to Remember me"), ["click#5"]); // label is a Text node
        assert_eq!(run(&s, "the checkbox next to newsletter"), ["click#12"]);
        assert_eq!(run(&s, "click the field under Username"), ["click#2"]);
        assert_eq!(run(&s, "click the button to the right of Sign in"), ["click#8"]);
        assert_eq!(run(&s, "premi il pulsante a destra di Sign in"), ["click#8"]);
        assert_eq!(run(&s, "clicca la casella accanto a Remember me"), ["click#5"]);
        assert_eq!(run(&s, "the tab left of Advanced"), ["click#21"]);
        assert_eq!(run(&invoices(), "click the delete button next to invoice 42"), ["click#22"]);
        assert_eq!(run(&invoices(), "the delete button below invoice 42"), ["click#32"]);
        none(&s, "click the checkbox next to Subscribe"); // anchor not found
        none(&s, "click the button below Password"); // three buttons equally near
        none(&s, "click the field under Password"); // the Password field itself, or the one after?
        none(&s, "click the button right of Cancel"); // only a disabled one there
        none(&s, "click the one below Username"); // no role
    }

    #[test]
    fn toggles_click_only_to_change_state() {
        let s = login();
        assert_eq!(run(&s, "turn on wifi"), ["click#14"]);
        assert_eq!(run(&s, "turn wi-fi on"), ["click#14"]);
        assert_eq!(run(&s, "attiva il wi-fi"), ["click#14"]);
        assert_eq!(run(&s, "turn off dark mode"), ["click#13"]);
        assert_eq!(run(&s, "check newsletter"), ["click#12"]); // unnamed box, by its label
        assert_eq!(run(&s, "turn on dark mode"), ["say:Dark mode is already on."]);
        assert_eq!(run(&s, "disattiva wifi"), ["say:Wi-Fi is already off."]);
        assert_eq!(run(&s, "uncheck newsletter"), ["say:It is already off."]);
        assert_eq!(run(&s, "turn on wifi then click sign in"), ["click#14", "click#7"]);
        // State unknown: a click could do the opposite.
        none(&s, "enable bluetooth");
        none(&s, "uncheck remember me");
        none(&s, "turn off public"); // a radio button can't be clicked off
        none(&s, "turn on the airplane mode");
    }

    #[test]
    fn set_fills_a_named_or_labelled_field() {
        let f = form();
        assert_eq!(run(&f, "set the email to Ada@Example.com"), ["set#4:Ada@Example.com"]);
        assert_eq!(run(&f, "fill in name with Ada Lovelace"), ["set#2:Ada Lovelace"]);
        assert_eq!(run(&f, "imposta il messaggio a Ciao a tutti"), ["set#8:Ciao a tutti"]);
        assert_eq!(run(&f, "set reference to WS-1"), ["set#6:WS-1"]); // exact beats "Confirm reference"
        assert_eq!(run(&f, "set confirm reference to WS-48213-QX"), ["set#7:WS-48213-QX"]);
        assert_eq!(run(&f, "set message to Hello, how are you?"), ["set#8:Hello, how are you"]);
        assert_eq!(run(&f, "set name to Ada then press enter"), ["set#2:Ada", "key:enter"]);
        assert_eq!(run(&f, "please set name to Ada please"), ["set#2:Ada"]);
        assert_eq!(run(&f, "set name to Ada to Bob"), ["set#2:Ada to Bob"]);
        assert_eq!(run(&login(), "set username to Ada Lovelace"), ["set#2:Ada Lovelace"]); // unnamed field, by its label
        assert_eq!(run(&login(), "set the search box to cats"), ["set#17:cats"]);
        none(&f, "set the message to a haiku about the sea"); // compose, not text
        none(&f, "set the field under Email to x"); // label + field: which one?
        none(&f, "set phone to 555"); // no such field
        none(&f, "set name to"); // no text
    }

    #[test]
    fn set_does_not_reach_for_a_far_field() {
        // "set the slider to 70" on a canvas page: the slider isn't a field,
        // and the address bar isn't next to the "Slider" text.
        let s = window(
            "Slider: 50 - Google Chrome",
            vec![at(el(1, "Edit", "Address and search bar"), 100, 10, 900, 40), at(el(2, "Text", "Slider: 50"), 40, 120, 200, 140), at(el(3, "Text", "Slider"), 40, 400, 120, 420)],
        );
        none(&s, "set the slider to 70");
    }

    #[test]
    fn large_snapshot_plans_fast() {
        // ~520 elements in 40 rows: a label, a field, a checkbox, buttons, links.
        let mut kids = Vec::new();
        for r in 0..40usize {
            let y = 40 + r as i32 * 40;
            let b = 1000 + r * 13;
            kids.push(at(el(b, "Text", &format!("Label {r}")), 10, y, 100, y + 24));
            kids.push(at(el(b + 1, "Edit", &format!("Field {r}")), 110, y, 300, y + 24));
            kids.push(at(valued(el(b + 2, "CheckBox", &format!("Option {r}")), "off"), 310, y, 330, y + 24));
            for k in 0..6usize {
                kids.push(at(el(b + 3 + k, "Button", &format!("Action {k} for row {r}")), 340 + k as i32 * 60, y, 395 + k as i32 * 60, y + 24));
            }
            for k in 0..4usize {
                kids.push(at(el(b + 9 + k, "Hyperlink", &format!("Link {k} in the long description of row number {r}")), 700 + k as i32 * 70, y, 765 + k as i32 * 70, y + 24));
            }
        }
        for t in 0..5usize {
            kids.push(at(el(900 + t, "TabItem", &format!("Tab {t}")), 10 + t as i32 * 90, 0, 95 + t as i32 * 90, 30));
        }
        let s = window("Big", kids);
        assert!(s.node_count > 500);
        let cases = [
            ("click action 3 for row 17", true),
            ("the field next to label 33", true),
            ("click the second tab", true),
            ("turn on option 12", true),
            ("set field 7 to hello world", true),
            ("something that matches nothing at all on this screen", false),
            ("click the button below label 20", false),
        ];
        let mut worst = std::time::Duration::ZERO;
        for (u, expect) in cases {
            assert_eq!(plan(u, &s).is_some(), expect, "{u:?}");
            let mut times: Vec<std::time::Duration> = (0..9)
                .map(|_| {
                    let t = std::time::Instant::now();
                    std::hint::black_box(plan(u, &s));
                    t.elapsed()
                })
                .collect();
            times.sort();
            println!("{:>8.3} ms  {u}", times[4].as_secs_f64() * 1000.0);
            worst = worst.max(times[4]);
        }
        // Release builds stay well under 1 ms; unoptimized ones are ~25x slower.
        let bound = if cfg!(debug_assertions) { 20 } else { 1 };
        assert!(worst < std::time::Duration::from_millis(bound), "slowest median plan took {worst:?}");
    }

    fn sidebar() -> Snapshot {
        let link = |id: usize, name: &str| UiNode { id, role: "Link".into(), name: name.into(), enabled: true, actionable: true, ..Default::default() };
        Snapshot {
            window_title: "Introduzione - Search Console - Helium".into(),
            root: node(0, "Window", "Search Console", vec![link(1, "Panoramica"), link(2, "Rendimento"), link(3, "Controllo URL"), link(4, "Performance"), link(5, "Pagine")]),
            node_count: 6,
        }
    }

    #[test]
    fn open_names_a_page_on_screen() {
        // "apri Rendimento": the sidebar link, not an app.
        let p = plan("apri Rendimento", &sidebar()).expect("plan");
        assert_eq!(p.actions, vec![Action::Click(Target { id: Some(2), name: Some("Rendimento".into()), role: None })]);
        let p = plan("Open performance", &sidebar()).expect("plan");
        assert_eq!(p.actions, vec![Action::Click(Target { id: Some(4), name: Some("Performance".into()), role: None })]);
    }

    #[test]
    fn a_misheard_app_name_finds_a_close_element() {
        let s = sidebar();
        assert_eq!(closest_named("Rendimento", &s).map(|n| n.id), Some(2));
        assert_eq!(closest_named("Rendimenti", &s).map(|n| n.id), Some(2));
        assert_eq!(closest_named("the Pagine", &s).map(|n| n.id), Some(5));
        assert!(closest_named("Spotify", &s).is_none());
        assert!(closest_named("", &s).is_none());
    }
}
