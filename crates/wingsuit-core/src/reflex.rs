//! Reflex layer: run simple spoken commands without a model.
//!
//! "click save", "premi uguale", "press 7", "scroll down", "torna indietro",
//! "type hello", "go to example.com" (browser address bar), "add 15 and 27"
//! (calculator buttons), "open the Downloads folder" are matched locally
//! against the current snapshot and turned into
//! actions in well under a millisecond, with zero tokens. It only fires when it
//! is confident; anything else returns `None` and goes to the model.
//!
//! Confidence rules:
//! - the whole utterance must fit a known pattern (no leftover words);
//! - an element target must match exactly one interactive element by name
//!   (exact, or a unique word-prefix of at least 4 characters);
//! - key commands only fire for a known key or shortcut phrase;
//! - several commands joined by "then" / "poi" / commas fire only if every
//!   part is confident.

use crate::action::{Action, Target};
use crate::ui::{Snapshot, UiNode};

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub actions: Vec<Action>,
    /// Human-readable summary, e.g. `click Button "Seven"`.
    pub summary: String,
}

/// Plan an utterance against the snapshot, or `None` if it needs the model.
pub fn plan(utterance: &str, snap: &Snapshot) -> Option<Plan> {
    // Typing takes the rest of the utterance verbatim (casing, commas and all).
    if matches!(split_verb(&strip_fillers(utterance)), Some((Verb::Type, _))) {
        let (_, a, s) = plan_one(utterance, snap, Verb::Type)?;
        return Some(Plan { actions: vec![a], summary: s });
    }
    // Whole-utterance patterns that need a particular screen: a browser's
    // address bar, a calculator's buttons.
    if let Some(p) = url_plan(utterance, snap).or_else(|| calc_plan(utterance, snap)) {
        return Some(p);
    }
    let parts = split_commands(utterance);
    if parts.is_empty() || parts.len() > 8 {
        return None;
    }
    let mut actions = Vec::new();
    let mut summary = Vec::new();
    let mut verb = Verb::Click; // later parts inherit the previous verb: "press 7, 8, equals"
    for part in parts {
        let (v, a, s) = plan_one(&part, snap, verb)?;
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

fn plan_one(text: &str, snap: &Snapshot, inherited: Verb) -> Option<(Verb, Action, String)> {
    let words = strip_fillers(text);
    if words.is_empty() {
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
        let target = focused_editable(&snap.root)?;
        let typed = original_tail(text, object.len())?;
        let t = Target { id: Some(target.id), name: non_empty(&target.name), role: None };
        return Some((Verb::Type, Action::Type { target: t, text: typed.clone() }, format!("type \"{typed}\" into {}", crate::ui::label(target))));
    }

    let object_phrase = strip_articles(&object).join(" ");
    let effective = verb.unwrap_or(inherited);

    // Element first: a visible button named like the object wins over a shortcut
    // with the same name ("Save", "Annulla").
    if !object_phrase.is_empty()
        && let Some(node) = find_element(snap, &object_phrase)
    {
        let t = Target { id: Some(node.id), name: non_empty(&node.name), role: None };
        let (action, what) = match effective {
            Verb::DoubleClick => (Action::DoubleClick(t), "double-click"),
            Verb::RightClick => (Action::RightClick(t), "right-click"),
            _ => (Action::Click(t), "click"),
        };
        return Some((effective, action, format!("{what} {}", crate::ui::label(node))));
    }

    // Keys: "press enter", "invio", "press escape".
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

/// Split "press 7, then plus, poi 8 e poi uguale" into commands.
fn split_commands(utterance: &str) -> Vec<String> {
    let lower = utterance.to_lowercase();
    let mut s = format!(" {} ", lower.replace([',', ';'], " | "));
    for sep in [" and then ", " then ", " e poi ", " poi ", " after that ", " dopo "] {
        s = s.replace(sep, " | ");
    }
    s.split('|').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect()
}

fn normalize_word(w: &str) -> String {
    w.trim_matches(|c: char| !c.is_alphanumeric() && c != '&' && c != '+').to_lowercase()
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
        if words.len() >= pat.len()
            && words.iter().take(pat.len()).map(String::as_str).eq(pat.iter().copied())
            && best.is_none_or(|(b, _)| pat.len() > b.len())
        {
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

/// The unique interactive element named `object`: exact match, else digit/word
/// alternative ("7" <-> "seven"), else a unique word-prefix (>= 4 chars).
fn find_element<'a>(snap: &'a Snapshot, object: &str) -> Option<&'a UiNode> {
    let mut nodes = Vec::new();
    fn walk<'a>(n: &'a UiNode, out: &mut Vec<&'a UiNode>) {
        if interactive(n) && !n.name.trim().is_empty() {
            out.push(n);
        }
        n.children.iter().for_each(|c| walk(c, out));
    }
    walk(&snap.root, &mut nodes);
    let unique = |pred: &dyn Fn(&str) -> bool| -> Option<&'a UiNode> {
        let hits: Vec<&&UiNode> = nodes.iter().filter(|n| pred(&norm_name(&n.name))).collect();
        (hits.len() == 1).then(|| *hits[0])
    };
    let mut candidates = vec![object.to_string()];
    for (d, w) in DIGITS {
        if object == *d {
            candidates.push(w.to_string());
        } else if object == *w {
            candidates.push(d.to_string());
        }
    }
    for c in &candidates {
        if let Some(n) = unique(&|name| name == c) {
            return Some(n);
        }
    }
    // Same button, another app's word for it: the first alias present wins.
    if let Some(group) = ALIASES.iter().find(|g| g.contains(&object)) {
        for alias in group.iter().filter(|a| **a != object) {
            if let Some(n) = unique(&|name| name == *alias) {
                return Some(n);
            }
        }
    }
    if object.chars().count() >= 4 {
        let prefix = format!("{object} ");
        if let Some(n) = unique(&|name| name.starts_with(&prefix)) {
            return Some(n);
        }
    }
    None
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
}