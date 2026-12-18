//! The engine: event-driven runtime behind `wingsuit live`, `wingsuit ask`
//! and the desktop app.
//!
//! Independent workers talk through channels:
//!
//! ```text
//! voice worker (thread) --SpeechStart/Partial/Final--+
//! UI events (COM threads) --changes-----------------+
//!                                                    v
//!                     agent loop (async) --turns--> fast brain  (Haiku session, text)
//!                          |   ^          --turns--> smart brain (Sonnet session, vision)
//!                          |   +------ text chunks ------+
//!                          v
//!                 executor + agent cursor
//! ```
//!
//! A command goes: reflex layer (no model) -> app memory -> fast brain (accessibility tree,
//! one or two steps) -> smart brain when needed: the fast brain says
//! `escalate` (the tree can't show what's needed, or the app must be
//! explored) or the task isn't done after two fast steps. The smart brain gets
//! screenshots, uses pixel actions, and works in an act -> look -> adjust loop.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::{mpsc, oneshot};
use wingsuit_core::Snapshot;
use wingsuit_core::ui::{RenderOptions, label};
use wingsuit_core::{Action, ParseError, Rect, parse_line};
use wingsuit_providers::{ClaudeSession, Interrupter, TurnResult, Usage};
use wingsuit_voice::{Mode, VoiceEvent};
use crate::platform::events::Watcher;
use crate::platform::vision::{self, Frame};
use crate::platform::Backend;
use wingsuit_core::Outcome;

use crate::config::{Activation, AgentConfig as AgentArgs, Target};
use crate::events::{AgentEvent, emit};
use crate::{audio as voice, helpers as win, log, prompt};

/// How one command went, for the eval harness (and anyone else who wants numbers).
#[derive(Debug, Clone, Default)]
pub struct CommandReport {
    /// What carried it out: "reflex", "launch" (open an app, no model),
    /// "replay" (app memory, no model), "fast", "vision" (fast model with
    /// screenshots) or "smart".
    pub path: &'static str,
    /// From `t0` (end of speech, or when the typed instruction was given).
    pub first_action_ms: Option<u64>,
    pub total_ms: u64,
    pub fast_steps: usize,
    pub vision_steps: usize,
    pub smart_steps: usize,
    pub finished: bool,
    pub stopped: bool,
    /// The command halted waiting for the user (confirmation or question)
    /// and nobody could answer (non-interactive run).
    pub blocked: Option<String>,
    pub outcome: String,
    /// Tokens and cost of this command only.
    pub usage: Usage,
    /// What was done, one line per step.
    pub steps: Vec<String>,
}

/// Step-log marker for read/expand: shown in full in the next snapshot.
const SHOWN_NEXT: &str = "-> shown in full next";

/// Set while the agent waits for the user's answer: the next utterance counts
/// as addressed to Wingsuit even without the wake phrase.
static EXPECT_REPLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Until when (ms since epoch) follow-up speech needs no wake phrase.
static FOLLOW_UP_UNTIL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// A command is running (speech meanwhile is queued, not dropped).
static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// A watcher kept between commands is dropped after this long without one.
const WATCHER_IDLE: Duration = Duration::from_secs(10 * 60);
/// How long after a command you can keep talking without "Hey Wingsuit"
/// (renewed whenever you start talking again).
const FOLLOW_UP: Duration = Duration::from_secs(30);
/// How long a question waits for its spoken (or typed) answer.
const ANSWER_WINDOW: Duration = Duration::from_secs(60);

/// A sentence that sounds unfinished when the silence starts ("select the
/// square above", "open Chrome and") waits this long for the rest...
const HOLD_CONNECTOR: Duration = Duration::from_millis(1300);
/// ...and this long if it just has no closing punctuation.
const HOLD_UNPUNCTUATED: Duration = Duration::from_millis(700);
/// A command with nothing to act on yet ("go to", "open the", "apri",
/// "search for"): people pause there to think how to say the name ("go to…
/// excalidraw.com" came 1.8 s later and "Go to" alone was dismissed).
const HOLD_COMMAND: Duration = Duration::from_millis(3000);

/// Whether `text` is only a command verb, maybe with a trailing preposition
/// or article: "Go to.", "open the", "search for", "vai su", "apri".
fn bare_command(text: &str) -> bool {
    const VERBS: &[&str] = &[
        "go", "go to", "open", "open up", "search", "search for", "look for", "look up", "find", "type", "write", "navigate to", "switch to", "show me",
        "vai", "vai su", "vai a", "apri", "aprimi", "cerca", "scrivi", "digita", "trova", "passa a", "mostrami",
    ];
    // Trailing words that still leave the command without an object.
    const TAIL: &[&str] = &["to", "the", "a", "an", "for", "on", "up", "su", "a", "al", "alla", "il", "lo", "la", "le", "gli", "un", "una", "per", "in"];
    const LEAD: &[&str] = &["please", "now", "ok", "okay", "and", "then", "ora", "adesso", "e", "poi"];
    let lower = text.to_lowercase();
    let mut words: Vec<&str> = lower.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric())).filter(|w| !w.is_empty()).collect();
    while words.first().is_some_and(|w| LEAD.contains(w)) {
        words.remove(0);
    }
    if words.is_empty() || words.len() > 4 {
        return false;
    }
    loop {
        if VERBS.contains(&words.join(" ").as_str()) {
            return true;
        }
        match words.last() {
            Some(w) if TAIL.contains(w) && words.len() > 1 => {
                words.pop();
            }
            _ => return false,
        }
    }
}

/// Whether a transcript sounds cut off mid-thought, and how long to wait for
/// the rest. People pause to think while describing something complex; a
/// fixed 0.5 s of silence cut them off and ran half an instruction.
fn unfinished(text: &str) -> Option<Duration> {
    const CONNECTORS: &[&str] = &[
        "and", "or", "but", "then", "so", "because", "the", "a", "an", "to", "of", "in", "on", "at", "with", "from", "for", "into", "onto", "by",
        "that", "which", "is", "my", "your", "this", "these", "those", "uh", "um", "er", "e", "o", "ma", "poi", "quindi", "il", "lo", "la", "gli",
        "le", "un", "una", "di", "da", "con", "su", "per", "tra", "fra", "che", "sopra", "sotto", "ehm",
    ];
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if bare_command(t) {
        return Some(HOLD_COMMAND);
    }
    let last = t.split_whitespace().last().unwrap_or("").trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    if CONNECTORS.contains(&last.as_str()) || t.ends_with(',') || t.ends_with("...") || t.ends_with('…') {
        return Some(HOLD_CONNECTOR);
    }
    if !t.ends_with(['.', '?', '!']) {
        return Some(HOLD_UNPUNCTUATED);
    }
    None
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// End the follow-up window now: the next instruction needs the wake phrase.
fn close_follow_up() {
    FOLLOW_UP_UNTIL.store(0, std::sync::atomic::Ordering::SeqCst);
}

fn open_follow_up() {
    FOLLOW_UP_UNTIL.store(now_ms() + FOLLOW_UP.as_millis() as u64, std::sync::atomic::Ordering::SeqCst);
}

/// Speech is addressed to Wingsuit without the wake phrase right now.
fn conversation_open() -> bool {
    BUSY.load(std::sync::atomic::Ordering::SeqCst) || now_ms() < FOLLOW_UP_UNTIL.load(std::sync::atomic::Ordering::SeqCst)
}

/// "stop", "cancel", "fermati"…: interrupt instead of queueing.
///
/// The whole utterance must be a stop: stop words plus fillers ("no no stop",
/// "wait, stop", "cancel that", "stop it please"). Anything else is an
/// instruction and queues: "stop the music", and "Can you cancel?", which was
/// "Can you castle?" misheard and cut a chess move short. A polite request
/// ("can you stop?") only stops with the unmistakable words, not "cancel"
/// or "wait", which sound like (or are) parts of instructions.
fn is_stop(text: &str) -> bool {
    const STOPS: &[&str] = &["stop", "cancel", "wait", "hold on", "never mind", "nevermind", "fermati", "ferma", "basta", "aspetta", "annulla"];
    // Unmistakable even after "can you" / "please".
    const FIRM: &[&str] = &["stop", "fermati", "ferma", "basta"];
    const FILLERS: &[&str] = &["no", "please", "ok", "okay", "oh", "hey", "wingsuit", "now", "just", "it", "that", "this", "everything", "all", "right", "per", "favore", "dai", "tutto"];
    const POLITE: &[&[&str]] = &[&["can", "you"], &["could", "you"], &["would", "you"], &["puoi"]];
    let t: String = text.chars().filter(|c| c.is_alphanumeric() || c.is_whitespace()).collect::<String>().to_lowercase();
    let mut words: Vec<&str> = t.split_whitespace().collect();
    if words.is_empty() || words.len() > 5 {
        return false;
    }
    let mut polite = false;
    for p in POLITE {
        if words.starts_with(p) {
            words.drain(..p.len());
            polite = true;
            break;
        }
    }
    let (mut hits, mut firm) = (0, true);
    let mut i = 0;
    while i < words.len() {
        if let Some(s) = STOPS.iter().find(|s| {
            let n = s.split(' ').count();
            words.len() >= i + n && words[i..i + n].join(" ") == **s
        }) {
            hits += 1;
            firm &= FIRM.contains(s);
            i += s.split(' ').count();
        } else if FILLERS.contains(&words[i]) {
            i += 1;
        } else {
            return false;
        }
    }
    hits > 0 && (!polite || firm)
}

/// "never mind", "forget it", "lascia stare"…: said as the answer to a
/// question, it dismisses the question and ends the command. The whole
/// utterance must be one (with fillers), like [`is_stop`]: "cancel the
/// meeting" or "no, the second one" are answers.
fn is_cancel(text: &str) -> bool {
    const CANCELS: &[&str] = &[
        "never mind", "nevermind", "cancel", "stop", "forget it", "forget about it", "nothing", "lascia stare", "lascia perdere", "annulla", "niente",
        "basta", "lascia", "fermati", "non importa",
    ];
    const FILLERS: &[&str] = &["no", "please", "ok", "okay", "oh", "hey", "wingsuit", "just", "it", "that", "all", "thanks", "thank", "you", "dai", "grazie", "allora", "per", "favore"];
    let t: String = text.chars().filter(|c| c.is_alphanumeric() || c.is_whitespace()).collect::<String>().to_lowercase();
    let words: Vec<&str> = t.split_whitespace().collect();
    if words.is_empty() || words.len() > 6 {
        return false;
    }
    let (mut i, mut hits) = (0, 0);
    while i < words.len() {
        if let Some(c) = CANCELS.iter().filter(|c| words[i..].starts_with(&c.split(' ').collect::<Vec<_>>())).max_by_key(|c| c.len()) {
            hits += 1;
            i += c.split(' ').count();
        } else if FILLERS.contains(&words[i]) {
            i += 1;
        } else {
            return false;
        }
    }
    hits > 0
}

/// The recap of `recent` (numbered commands) for a brain whose session last
/// took part in command `told`, during command `now`: every entry when
/// `all` (a fresh session), else only those after `told`.
fn recap(recent: &VecDeque<(u64, String)>, now: u64, told: u64, all: bool) -> Option<String> {
    let missed = |n: u64| n > told && n < now;
    let lines: Vec<String> = recent.iter().filter(|(n, _)| all || missed(*n)).map(|(_, r)| format!("- {r}")).collect();
    if lines.is_empty() {
        return None;
    }
    let head = if all {
        "Earlier commands in this conversation (most recent last; for follow-ups like \"another one\" or \"undo that\"):"
    } else {
        "Since your last turn, these commands were handled without you (most recent last; the screen may have changed, and follow-ups like \"no, actually…\" or \"another one\" refer to the latest):"
    };
    Some(format!("{head}\n{}\n", lines.join("\n")))
}

/// What the model is told about speech heard without the wake phrase. It comes
/// seconds after the user's last command, so it is usually their next one:
/// "Pawn 2G6" in a chess game, "Can you close all of these?" after a search
/// were ignored as background talk, and then needed the wake phrase. Ignoring
/// the user costs a repeat; acting on the TV is rarer (long narration is
/// dropped before this) and risky clicks are confirmed anyway.
fn unaddressed_note(last: Option<&str>) -> String {
    let after = last.map(|l| format!(" right after the last command ({})", win::short(l, 160))).unwrap_or_default();
    format!(
        "(Heard without the wake phrase{after}. It is most likely the user's next instruction: carry it out if it reads as a request about this computer, even terse or misheard (\"pawn to g6\", \"close all of these\"), especially when it continues what they were doing. Reply only ignore if it plainly isn't addressed to you: narration, a line from a video or the TV, the user talking to someone else. Never ignore a request just because you can't or shouldn't do it: say why, then done.)\n"
    )
}

/// The user's answers to this command's questions, for the first message of a
/// brain taking over: the escalated brain was told only the original words
/// ("Ari Demento", answered "open Rudimental", was ignored as not meant for
/// it; "without using any hints" was lost and the hint clicks repeated).
fn answers_note(answers: &[(String, String)]) -> String {
    answers
        .iter()
        .map(|(q, a)| format!("You asked: \"{q}\" The user answered: \"{a}\" (part of the instruction: where it changes or limits it, the answer wins)\n"))
        .collect()
}

/// Why `ignore` was refused, for the model.
const IGNORE_REFUSED: &str = "the user said this to you directly (wake phrase, push-to-talk or an answer to your question), so it is meant for you. Carry it out; if you can't, say why or ask what they meant, then done.";

/// What the model hears after open_app found no such app: names are often
/// misheard ("Ari Demento" was "apri Rendimento", a page in the sidebar), so
/// a close match on screen comes first, then asking, never a silent end.
fn open_failed_note(name: &str, snap: &Snapshot) -> String {
    match wingsuit_core::reflex::closest_named(name, snap) {
        Some(n) => format!(
            "(No app is called \"{name}\". On screen there is {} \"{}\"#{}: if that's what the user meant, click it; otherwise ask which app or page they meant, or say you can't find it, then done.)",
            n.role, n.name, n.id
        ),
        None => format!("(No app is called \"{name}\". Don't guess other names: ask the user what they meant (it may be misheard), or say you can't find an app called \"{name}\", then done.)"),
    }
}

/// The instruction with the user's answers, for matching notes from memory.
fn with_answers(text: &str, answers: &[(String, String)]) -> String {
    answers.iter().fold(text.to_string(), |s, (_, a)| format!("{s} {a}"))
}

/// The smart brain gets [`ESCALATED_SMART_THINKING_CAP`]: it takes over from
/// a brain that already tried this command (handed over, stalled, overthought,
/// a done that changed nothing), or it starts because the task needs reasoning
/// (the wording, or memory's odds). Not when it is just the first brain for a
/// drawing or a custom-drawn window: those need eyes, not long thought.
fn smart_escalated(needs_reasoning: bool, fast_steps: usize, vision_steps: usize) -> bool {
    needs_reasoning || fast_steps + vision_steps > 0
}

/// The cap after a brain overthought twice: 4x its normal one, never below
/// what it already had this command (a raised escalation cap).
fn lifted_cap(normal: u64, current: u64) -> u64 {
    (normal * 4).max(current)
}

/// The instruction needs reasoning (a puzzle): the vision brain hands such
/// tasks over at once ("Solve the first number" on sudoku.com: ~1.5 s lost
/// on its turn, again after the user's answer), so the smart one starts.
fn needs_reasoning(text: &str) -> bool {
    const CUES: &[&str] = &["solve", "solves", "solving", "puzzle", "puzzles", "riddle", "risolvi", "risolvere", "enigma"];
    text.split(|c: char| !c.is_alphanumeric()).any(|w| CUES.contains(&w.to_lowercase().as_str()))
}

/// A drawing request ("draw a house", "disegna un quadrato", "sketch a
/// diagram"): shapes placed by pixels and checked by eye, which the vision
/// brain rushed ("drag, done" drew nothing). The smart brain starts, with
/// screenshots.
fn is_drawing(text: &str) -> bool {
    const CUES: &[&str] = &[
        "draw", "drawing", "sketch", "doodle", "diagram", "flowchart", "disegna", "disegnami", "disegnare", "disegno", "schizza", "abbozza", "diagramma",
    ];
    text.split(|c: char| !c.is_alphanumeric()).any(|w| CUES.contains(&w.to_lowercase().as_str()))
}

/// Whether the reflex layer may handle `text`: anything but "open X" where
/// an app is called X (that's launched; Chrome's menu button is "Chrome").
fn reflex_before_launch(text: &str, app_exists: impl Fn(&str) -> bool) -> bool {
    win::app_launch_target(text).is_none_or(|name| !app_exists(&name))
}

/// A done summary that reports failure ("Could not open Search Console"):
/// what led there is no recipe.
fn reports_failure(summary: &str) -> bool {
    const CUES: &[&str] = &["could not", "couldn't", "couldn’t", "can't", "can’t", "cannot", "unable to", "failed", "not possible", "no app called", "not found", "non riesco", "impossibile"];
    let s = summary.to_lowercase();
    CUES.iter().any(|c| s.contains(c))
}

/// Turns multi-line tool-call XML into one action line:
/// `<invoke name="wait">` / `<parameter name="ms">2000</parameter>` / `</invoke>`
/// -> `wait 2000`. Other lines pass through.
#[derive(Default)]
struct XmlLines {
    open: Option<(String, Vec<String>)>,
}

impl XmlLines {
    fn feed(&mut self, line: &str) -> Option<String> {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("<invoke name=\"")
            && !l.contains("</invoke>")
        {
            let name = rest.split('"').next().unwrap_or_default().to_string();
            let inline = rest.split_once('>').map(|(_, v)| v.trim().to_string()).filter(|v| !v.is_empty());
            self.open = Some((name, inline.into_iter().collect()));
            return None;
        }
        if let Some((name, args)) = self.open.as_mut() {
            if l.starts_with("</invoke>") {
                let line = format!("{name} {}", args.join(" "));
                self.open = None;
                return Some(line);
            }
            let value = if l.starts_with("<parameter") {
                l.split_once('>').map(|(_, v)| v.trim_end_matches("</parameter>").trim().to_string())
            } else if !l.is_empty() {
                Some(l.to_string())
            } else {
                None
            };
            if let Some(v) = value.filter(|v| !v.is_empty()) {
                args.push(v);
            }
            return None;
        }
        Some(line.to_string())
    }
}

/// Marker for "no chunk, just woke up to check the stop button".
const TICK: &str = "\u{0}";

pub(crate) enum Voice {
    SpeechStart,
    /// A live transcript, and whether the speaker just went quiet.
    Partial(String, bool),
    /// `addressed`: push-to-talk, the wake phrase, an answer to a question,
    /// or what follows a bare "Hey Wingsuit". Otherwise it was only heard
    /// while the follow-up window was open (or a command ran) and may be a
    /// video or someone else talking.
    Final { text: String, speech_end: Instant, addressed: bool },
    End,
}

/// The fast brain's first step, started on a complete-sounding live
/// transcript while the user may still be talking. Its reply is buffered, not
/// executed, until the final transcript confirms the text.
struct Speculation {
    text: String,
    rx: mpsc::UnboundedReceiver<String>,
    done: oneshot::Receiver<Result<TurnResult>>,
    started: Instant,
}

/// Same words, case and punctuation aside.
fn same_words(a: &str, b: &str) -> bool {
    let n = |s: &str| s.split_whitespace().map(|w| w.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>()).filter(|w| !w.is_empty()).collect::<Vec<_>>();
    n(a) == n(b)
}

/// The vision brain's first step, started alongside the fast brain's when the
/// instruction sounds visual: if the fast brain escalates without acting, the
/// vision reply is already on its way (saves the ~1 s handover).
struct VisionAhead {
    rx: mpsc::UnboundedReceiver<String>,
    done: oneshot::Receiver<Result<TurnResult>>,
    frame: Frame,
    started: Instant,
}

/// The instruction names something the accessibility tree rarely shows: a
/// colour, a shape, an icon, a grid position, a drag or a slider. (In the
/// evals, every fast-brain escalation to vision had one of these.)
fn sounds_visual(text: &str) -> bool {
    const CUES: &[&str] = &[
        "square", "squares", "circle", "circles", "triangle", "shape", "shapes", "star", "heart", "arrow", "icon", "icons", "picture", "image",
        "photo", "logo", "colour", "color", "red", "blue", "green", "yellow", "orange", "purple", "pink", "black", "white", "grey", "gray",
        "drag", "slider", "grid", "row", "column", "cell", "canvas", "draw", "card", "quadrato", "casella", "cerchio", "icona", "immagine",
        "rosso", "rossa", "blu", "verde", "giallo", "gialla", "trascina", "riga", "colonna", "griglia",
    ];
    text.split(|c: char| !c.is_alphanumeric()).any(|w| CUES.contains(&w.to_lowercase().as_str()))
}

/// Elements outlined and tagged on screenshots: the ones the model can act on
/// by id (clickable or editable), visible in the window, not huge; at most
/// [`MAX_MARKS`]. Off with `WINGSUIT_VISION_MARKS=0`.
fn marks(snap: &Snapshot) -> Vec<(wingsuit_core::Rect, usize)> {
    if std::env::var_os("WINGSUIT_VISION_MARKS").is_some_and(|v| v == "0") {
        return Vec::new();
    }
    let win = snap.root.rect;
    let area = |r: &wingsuit_core::Rect| ((r.right - r.left).max(0) as i64) * ((r.bottom - r.top).max(0) as i64);
    let big = area(&win) * 2 / 5;
    let mut out = Vec::new();
    let mut stack = vec![&snap.root];
    while let Some(n) = stack.pop() {
        stack.extend(n.children.iter().rev());
        let r = n.rect;
        if n.id == snap.root.id || !(n.actionable || n.editable) || area(&r) < 16 || area(&r) > big {
            continue;
        }
        if r.right <= win.left || r.left >= win.right || r.bottom <= win.top || r.top >= win.bottom {
            continue;
        }
        out.push((r, n.id));
        if out.len() >= MAX_MARKS {
            break;
        }
    }
    out
}

/// At most this many elements are tagged on a screenshot (more is clutter).
const MAX_MARKS: usize = 120;

/// A screenshot of the snapshot's window, with its elements marked: what the
/// vision brain is sent.
pub fn screenshot(snap: &Snapshot) -> Result<Frame> {
    let m = marks(snap);
    let f = vision::capture_marked(snap.root.rect, &m)?;
    MARKED.store(m.len(), std::sync::atomic::Ordering::Relaxed);
    Ok(f)
}

/// How many elements the last screenshot tagged (for its description).
static MARKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// What's drawn on the screenshot: the grid and element tags, when on.
fn grid_note() -> String {
    let mut s = String::new();
    if vision::grid() {
        s.push_str(&format!(" A faint magenta grid is drawn every {} px, labelled with its x (top edge) and y (left edge) coordinate: read positions off it.", vision::GRID_STEP));
    }
    if MARKED.load(std::sync::atomic::Ordering::Relaxed) > 0 {
        s.push_str(" Elements from the snapshot are outlined in blue with their #id in a blue tag at their top-left corner: to act on something you see that has a tag, use that element (click #12, set #7 text) instead of pixel actions; pixel actions are for things without a tag.");
    }
    s
}

/// Words that forbid what follows ("without hints", "don't save").
const NEGATIONS: &[&str] = &["without", "no", "don't", "dont", "never", "avoid", "except", "not", "senza", "non", "mai", "evita"];
/// Words between a negation and what it forbids.
const LIMIT_FILLER: &[&str] = &[
    "using", "use", "any", "the", "a", "an", "to", "it", "my", "your", "of", "with", "do", "try", "trying", "usare", "nessun", "nessuna", "alcun", "il", "la", "lo", "i", "gli", "le", "un",
    "una", "di",
];

/// A word reduced for comparing forms: "hints"/"hint", "closing"/"closed",
/// "saving"/"saved".
fn stem(w: &str) -> &str {
    for suffix in ["ing", "ed", "es", "s"] {
        if let Some(s) = w.strip_suffix(suffix)
            && s.len() >= 3
        {
            return s;
        }
    }
    w
}

fn lower_words(s: &str) -> Vec<String> {
    s.replace('’', "'").split(|c: char| !(c.is_alphanumeric() || c == '\'')).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

/// A limit in `asked` that `did` (the done's summary, the steps taken)
/// mentions breaking: (the limit as said, the word that breaks it). A mention
/// right after a negation ("without a hint") keeps to it.
fn broken_limit(asked: &str, did: &[String]) -> Option<(String, String)> {
    let words = lower_words(asked);
    let mut limits: Vec<(String, String)> = Vec::new();
    for (i, w) in words.iter().enumerate() {
        if !NEGATIONS.contains(&w.as_str()) && !w.ends_with("n't") {
            continue;
        }
        if let Some((j, target)) = words.iter().enumerate().skip(i + 1).find(|(_, t)| !LIMIT_FILLER.contains(&t.as_str())).filter(|(_, t)| t.len() >= 3) {
            limits.push((words[i..=j].join(" "), stem(target).to_string()));
        }
    }
    for line in did {
        let said = lower_words(line);
        for (k, w) in said.iter().enumerate() {
            let negated = said[k.saturating_sub(3)..k].iter().any(|n| NEGATIONS.contains(&n.as_str()) || n.ends_with("n't"));
            if negated {
                continue;
            }
            if let Some((limit, _)) = limits.iter().find(|(_, s)| w.starts_with(s.as_str())) {
                return Some((limit.clone(), w.clone()));
            }
        }
    }
    None
}

/// Text a done summary quotes as visible: a quote of 3+ characters right
/// after "reads", "shows", "says", "displays", "title" or "now" ("the title
/// now reads \"X\""). Other quotes name things ("replaced \"cat\" with
/// \"dog\"", "fixed \"youre\"") and aren't claims.
fn quoted_claims(summary: &str) -> Vec<String> {
    const CUES: &[&str] = &["reads", "read", "shows", "show", "showing", "says", "say", "displays", "display", "title", "now", "is"];
    let s = summary.replace(['\u{201c}', '\u{201d}'], "\"");
    let parts: Vec<&str> = s.split('"').collect();
    let mut out = Vec::new();
    for k in (1..parts.len()).step_by(2) {
        let before = parts[k - 1].trim_end().trim_end_matches(':').to_lowercase();
        let last = before.split_whitespace().last().unwrap_or("");
        let q = parts[k].trim();
        if CUES.contains(&last) && q.chars().count() >= 3 && !q.contains('↵') {
            out.push(q.to_string());
        }
    }
    out
}

/// Speech heard without the wake phrase longer than this is narration (a
/// video, the TV), not an instruction: dropped without asking the model.
const UNADDRESSED_MAX_WORDS: usize = 30;
/// Unaddressed speech longer than this skips the reflex layer (the model
/// decides whether it was meant for Wingsuit at all).
const UNADDRESSED_REFLEX_WORDS: usize = 6;

enum Req {
    Turn { text: String, image: Option<Arc<[u8]>>, chunks: mpsc::UnboundedSender<String>, done: oneshot::Sender<Result<TurnResult>> },
    Rotate(oneshot::Sender<()>),
    ThinkingCap(Option<u64>),
}

/// Thinking caps per turn (estimated tokens). Haiku thinks 100-300 tokens on
/// ordinary steps; Sonnet once thought 6k tokens (45 s) before acting.
const FAST_THINKING_CAP: u64 = 500;
const SMART_THINKING_CAP: u64 = 1500;
/// The vision brain (fast model with screenshots) thinks a little more than
/// the fast one: it reads an image.
const VISION_THINKING_CAP: u64 = 400;
/// The smart brain's cap for a command that escalated to it (the fast or
/// vision brain handed it over, stalled or overthought; memory or the wording
/// says it needs reasoning). Those are the reasoning tasks: at 1500 Sonnet
/// pressed sudoku.com's hint button instead of working out a number, and on
/// chess the vision brain handed over "needing to think more" on most moves.
/// ~5k tokens is room to work a cell or a move out (~30 s at worst), still
/// short of the 6k-token, 45 s stalls the normal cap exists to stop.
///
/// Only the cap changes, not the effort: `--effort` is a flag of the claude
/// process, so a higher effort would mean a fresh session (~1.5 s) at the very
/// step that already waited for a handover. The cap is a plain per-turn
/// setting and costs nothing until the model actually thinks longer.
const ESCALATED_SMART_THINKING_CAP: u64 = 5000;

/// The backup session shuts down after this long without speech or commands
/// (`WINGSUIT_BACKUP_IDLE_MIN` changes it) and starts again when someone talks.
fn backup_idle_after() -> Duration {
    let min = std::env::var("WINGSUIT_BACKUP_IDLE_MIN").ok().and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(10.0);
    Duration::from_secs_f64(min.max(0.5) * 60.0)
}

/// No first token from the fast brain after this long (usually ~1 s; seen:
/// 9-10 s on a slow request): ask the backup session too.
const BACKUP_AFTER: Duration = Duration::from_millis(2500);
/// The agent cursor dot (18 px) around a pixel action, in screen pixels: left
/// out when comparing screenshots. Only the dot: what a click highlights next
/// to it (a selected cell) must count.
const CURSOR_RADIUS: f32 = 12.0;
/// Steps the vision brain gets before the smart one takes over.
const MAX_VISION_STEPS: usize = 4;
/// Invalid or stray lines in one reply before it's cut off as a loop.
const MAX_INVALID_LINES: usize = 6;

const SESSION_RULES: &str = "

This is an ongoing session: you will receive several messages over time.
- A message starting with CONTEXT ONLY gives you the current screen while the user is still speaking: reply with exactly: ok
- An Instruction message is something to do now. If it says the screen is unchanged, use the most recent snapshot.
- Element ids are stable for the whole session: an element keeps its #id across snapshots.
- \"Screen changes\" messages list only what changed since the previous screen (+ appeared, - disappeared); everything else is as before.
- Earlier instructions and what you did are in the conversation, so follow-ups like \"do it again\" or \"undo that\" refer to them.";

/// One brain: a session actor plus what it has seen.
struct Brain {
    name: &'static str,
    tx: mpsc::UnboundedSender<Req>,
    interrupter: Interrupter,
    /// Last screen this brain has seen (for change lists).
    screen: Option<Snapshot>,
    /// Which text fields that screen showed in full (`read` ids, all fields).
    fields: (Vec<usize>, bool),
    context: u64,
    last_turn: Option<Instant>,
    /// Rotate past this many tokens of history.
    budget: u64,
    /// Normal thinking cap per turn.
    cap: u64,
    /// The cap in force for the current command (`cap` unless raised).
    current_cap: u64,
    /// The cap is lifted for the current command (it kept needing more).
    cap_lifted: bool,
    /// The last command (`Engine::commands`) this brain's session took part
    /// in: later ones in `recent` were handled by the other brains, and it
    /// hears about them before its next turn.
    told: u64,
}

impl Brain {
    async fn start(name: &'static str, model: String, system: String, effort: Option<String>, budget: u64, cap: u64) -> Result<Self> {
        let binary = std::env::var_os("WINGSUIT_CLAUDE_PATH").map(PathBuf::from);
        let mut session = ClaudeSession::start(binary, &model, system, effort).await?;
        session.thinking_cap = Some(cap);
        let interrupter = session.interrupter();
        let (tx, mut rx) = mpsc::unbounded_channel::<Req>();
        tokio::spawn(async move {
            while let Some(req) = rx.recv().await {
                match req {
                    Req::Turn { text, image, chunks, done } => {
                        let r = session.turn_with_image(&text, image.as_deref(), chunks).await;
                        let _ = done.send(r);
                    }
                    Req::Rotate(done) => {
                        let _ = session.rotate().await;
                        let _ = done.send(());
                    }
                    Req::ThinkingCap(cap) => session.thinking_cap = cap,
                }
            }
        });
        Ok(Self { name, tx, interrupter, screen: None, fields: (Vec::new(), false), context: 0, last_turn: None, budget, cap, current_cap: cap, cap_lifted: false, told: 0 })
    }

    /// The task really needs reasoning (cut off twice): allow 4x for this
    /// command (or keep a higher raised cap).
    fn lift_cap(&mut self) {
        self.cap_lifted = true;
        self.set_cap(lifted_cap(self.cap, self.current_cap));
    }

    /// At least `cap` for the rest of this command; `false` if it already was.
    fn raise_cap(&mut self, cap: u64) -> bool {
        if self.current_cap >= cap {
            return false;
        }
        self.set_cap(cap);
        true
    }

    fn restore_cap(&mut self) {
        self.cap_lifted = false;
        if self.current_cap != self.cap {
            self.set_cap(self.cap);
        }
    }

    fn set_cap(&mut self, cap: u64) {
        self.current_cap = cap;
        let _ = self.tx.send(Req::ThinkingCap(Some(cap)));
    }

    fn over_budget(&self) -> bool {
        self.context > self.budget
    }

    fn send(&self, text: String, image: Option<Arc<[u8]>>) -> (mpsc::UnboundedReceiver<String>, oneshot::Receiver<Result<TurnResult>>) {
        let (chunks, rx) = mpsc::unbounded_channel();
        let (done, done_rx) = oneshot::channel();
        let _ = self.tx.send(Req::Turn { text, image, chunks, done });
        (rx, done_rx)
    }

    fn record(&mut self, u: &Usage) {
        self.context = u.total_input() + u.output;
        self.last_turn = Some(Instant::now());
    }

    /// Fresh session when the history is big (re-read every turn), the
    /// 5-minute cache has expired anyway, or `force` (and it has any history).
    async fn maybe_rotate(&mut self, force: bool) {
        if self.last_turn.is_some_and(|t| force || self.context > self.budget || t.elapsed() > Duration::from_secs(270)) {
            let (d, w) = oneshot::channel();
            let _ = self.tx.send(Req::Rotate(d));
            let _ = w.await;
            log!("({} brain: fresh session, history was {} tokens)", self.name, self.context);
            self.screen = None;
            self.context = 0;
            self.last_turn = None;
        }
    }

    /// Nothing (already seen), a change list, or the full snapshot.
    fn screen_message(&mut self, snap: &Snapshot, opts: &RenderOptions) -> Option<String> {
        let msg = match self.screen.as_ref().and_then(|prev| snap.diff_from(prev, opts)) {
            Some(d) if d.is_empty() => return None,
            Some(d) => format!("Screen changes since the last snapshot (+ appeared, - disappeared; other ids unchanged):\n{d}"),
            None => format!("Current snapshot:\n{}", snap.render(opts.clone())),
        };
        self.screen = Some(snap.clone());
        Some(msg)
    }
}

pub(crate) struct Engine<'a> {
    agent: &'a AgentArgs,
    /// Which window commands start in (the eval changes it per task).
    pub(crate) target: Target,
    pub(crate) backend: Backend,
    pub(crate) overlay: Option<crate::platform::overlay::Overlay>,
    fast: Brain,
    smart: Brain,
    /// The fast model with screenshots and the smart prompt: tried before the
    /// smart brain on vision tasks (a third of the cost). `None` = off.
    vision: Option<Brain>,
    total: Usage,
    memory: crate::memory::Memory,
    /// Recent commands and how they ended, recapped for the smart brain (its
    /// session starts fresh for every command).
    recent: VecDeque<(u64, String)>,
    /// Commands so far (numbers the entries in `recent`).
    commands: u64,
    /// The command being run was heard without the wake phrase (see Voice::Final),
    /// and the user hasn't answered a question of ours since: only then may the
    /// model reply `ignore`.
    pub(crate) heard_unaddressed: bool,
    /// The user's answers to this command's questions, (question, answer):
    /// part of the instruction for every brain that takes over.
    answers: Vec<(String, String)>,
    /// Where (screen px) the last action in this conversation landed: what
    /// "it" / "above it" / "there" refer to in the next instruction.
    last_point: std::cell::Cell<Option<(i32, i32)>>,
    /// `zoom x y` asked for a close-up of the last screenshot around this
    /// point: the next step sends it instead of a new screenshot.
    zoom_at: std::cell::Cell<Option<(f32, f32)>>,
    /// A first fast step started on the live transcript before the user
    /// finished (see [`Engine::speculate`]).
    spec: Option<Speculation>,
    /// A speculation was thrown away: tell the fast brain its instruction
    /// was never carried out.
    spec_discarded: bool,
    /// When the last command ended: within the follow-up window the vision
    /// brain keeps its session (it remembers what it just did and saw).
    last_command_end: Option<Instant>,
    /// A warm, always-fresh second fast session: when the fast brain's first
    /// token is late, it gets the same message and whichever answers first
    /// carries on (see [`Engine::first_chunk`]).
    backup: Option<Brain>,
    /// The vision brain's look-ahead for this command, if started.
    vision_ahead: Option<VisionAhead>,
    /// How to start the backup again after an idle shut-off (model, system
    /// prompt, effort); `None` = no backup.
    backup_spec: Option<(String, String, Option<String>)>,
    /// A backup session starting in the background.
    backup_starting: Option<tokio::task::JoinHandle<Result<Brain>>>,
    /// Last time someone spoke or a command ran (the backup idles off).
    last_activity: Instant,
    /// The losing turn of a raced step, to count its tokens.
    backup_loser: Option<oneshot::Receiver<Result<TurnResult>>>,
    /// Someone can answer confirmations and questions (false in the eval:
    /// the command stops instead of waiting).
    interactive: bool,
    /// UI events of the last target window, kept (paused) across commands:
    /// subscribing costs ~150 ms (see [`Engine::watch`]).
    watcher: Option<Watcher>,
    /// How to answer a question, shown with it ("just say it, or hold Right
    /// Option"): names the configured push-to-talk keys.
    answer_hint: String,
}

impl<'a> Engine<'a> {
    async fn start(agent: &'a AgentArgs, target: &'a Target) -> Result<Engine<'a>> {
        Self::start_with(agent, target, crate::memory::Memory::default(), true).await
    }

    pub(crate) async fn start_with(agent: &'a AgentArgs, target: &'a Target, memory: crate::memory::Memory, interactive: bool) -> Result<Engine<'a>> {
        let fast_model = agent.model.clone().unwrap_or_else(|| "haiku".into());
        let fast_system = format!("{}{}{SESSION_RULES}", prompt::SYSTEM, prompt::PLATFORM);
        let fast = Brain::start("fast", fast_model.clone(), fast_system.clone(), Some(agent.effort.clone()), 12_000, FAST_THINKING_CAP);
        let backup_spec = std::env::var_os("WINGSUIT_NO_BACKUP").is_none().then(|| (fast_model.clone(), fast_system.clone(), Some(agent.effort.clone())));
        let backup = async {
            let (m, s, e) = backup_spec.clone()?;
            Brain::start("fast", m, s, e, 12_000, FAST_THINKING_CAP).await.ok()
        };
        let (fast, backup) = tokio::join!(fast, backup);
        let fast = fast?;
        // The smart brain starts fresh for every command (old screenshots would
        // be re-read on every step) and mid-command past 30k tokens; recent
        // commands are recapped in text instead.
        let smart = Brain::start("smart", agent.smart_model.clone(), format!("{}{}{SESSION_RULES}", prompt::SMART, prompt::PLATFORM), Some(agent.smart_effort.clone()), 30_000, SMART_THINKING_CAP);
        let vision_model = agent.vision_model.clone().filter(|m| !m.is_empty() && m != "off");
        let vision = async {
            match vision_model {
                Some(m) => Brain::start("vision", m, format!("{}{}{}{SESSION_RULES}", prompt::SMART, prompt::VISION_FIRST, prompt::PLATFORM), Some(agent.effort.clone()), 30_000, VISION_THINKING_CAP).await.map(Some),
                None => Ok(None),
            }
        };
        let (smart, vision) = tokio::try_join!(smart, vision)?;
        let backend = Backend::new()?;
        let overlay = if agent.no_overlay { None } else { crate::platform::overlay::Overlay::start().ok() };
        // Esc (or grabbing the mouse) stops the running command.
        crate::platform::stop::watch_keys();
        Ok(Self { agent, target: target.clone(), backend, overlay, fast, smart, vision, total: Usage::default(), memory, recent: VecDeque::new(), commands: 0, heard_unaddressed: false, answers: Vec::new(), last_point: std::cell::Cell::new(None), zoom_at: std::cell::Cell::new(None), spec: None, spec_discarded: false, last_command_end: None, backup, backup_spec, backup_starting: None, last_activity: Instant::now(), backup_loser: None, vision_ahead: None, interactive, watcher: None, answer_hint: "type it".into() })
    }

    pub(crate) fn total_usage(&self) -> &Usage {
        &self.total
    }

    /// The brain for this step: fast (tree only), or with screenshots the
    /// vision brain first and the smart one once it's `heavy`.
    fn brain(&self, smart: bool, heavy: bool) -> &Brain {
        match (smart, heavy, &self.vision) {
            (false, _, _) => &self.fast,
            (true, false, Some(v)) => v,
            _ => &self.smart,
        }
    }

    fn brain_mut(&mut self, smart: bool, heavy: bool) -> &mut Brain {
        match (smart, heavy, &mut self.vision) {
            (false, _, _) => &mut self.fast,
            (true, false, Some(v)) => v,
            _ => &mut self.smart,
        }
    }

    /// Forget the conversation: fresh sessions for both brains and no recap
    /// of earlier commands (so eval tasks don't influence each other).
    pub(crate) async fn reset_conversation(&mut self) {
        self.recent.clear();
        self.last_point.set(None);
        self.fast.maybe_rotate(true).await;
        self.smart.maybe_rotate(true).await;
        if let Some(v) = &mut self.vision {
            v.maybe_rotate(true).await;
        }
    }

    /// Run remembered steps by element name, waiting (up to ~2.5 s each) for
    /// each element to appear. Pixel steps and risky clicks aren't replayed.
    fn replay(&self, steps: &[String], window: &mut crate::platform::Window, t0: Instant, first_action: &mut Option<Instant>) -> std::result::Result<(), String> {
        let ms = |t: Instant| t.saturating_duration_since(t0).as_millis();
        let actions: Vec<Action> = steps
            .iter()
            .map(|s| match parse_line(s) {
                Some(Ok(a)) => Ok(a),
                _ => Err(format!("can't read step \"{s}\"")),
            })
            .collect::<std::result::Result<_, _>>()?;
        if actions.iter().any(|a| pixel_of(a).is_some() || matches!(a, Action::Drag(..))) {
            return Err("it involves pixel positions".into());
        }
        for action in actions {
            if crate::platform::stop::requested() {
                return Err("stopped".into());
            }
            match &action {
                Action::OpenApp(n) => *window = self.backend.open_app(n).map(|(_, w)| w).map_err(|e| e.to_string())?,
                Action::SwitchTo(q) => *window = self.backend.switch_to(q).map_err(|e| e.to_string())?,
                _ => {
                    let deadline = Instant::now() + Duration::from_millis(2500);
                    loop {
                        let w = crate::helpers::front_of_app(&self.backend, window);
                        let snap = self.backend.snapshot(&w).map_err(|e| e.to_string())?;
                        let target = match action.target() {
                            // Remembered steps carry names only.
                            Some(t) => match snap.snapshot.resolve(&wingsuit_core::Target { id: None, ..t.clone() }) {
                                Ok(r) => Some(r.id),
                                Err(e) if Instant::now() < deadline => {
                                    let _ = e;
                                    std::thread::sleep(Duration::from_millis(120));
                                    continue;
                                }
                                Err(e) => return Err(e),
                            },
                            None => None,
                        };
                        if wingsuit_core::safety::needs_confirmation(&action, target.and_then(|i| snap.snapshot.find(i))).is_some() {
                            return Err("a step needs your confirmation".into());
                        }
                        if win::ends_wingsuit(&self.backend, &snap, &action, target, None) {
                            self.say_cant_quit();
                            return Err("a step would quit Wingsuit itself".into());
                        }
                        if let Some(n) = target.and_then(|i| snap.snapshot.find(i)) {
                            self.look(n.rect);
                        }
                        first_action.get_or_insert(Instant::now());
                        self.backend.execute(&snap, &action, target).map_err(|e| e.to_string())?;
                        log!("[end+{:>4} ms]   > {} (from memory)", ms(Instant::now()), short_action(&action));
                        emit(AgentEvent::Acting(short_action(&action)));
                        *window = w;
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// Tell the user Wingsuit won't quit itself, and how they can.
    fn say_cant_quit(&self) {
        log!("wingsuit: {}", win::CANT_QUIT_MYSELF);
        emit(AgentEvent::Say(win::CANT_QUIT_MYSELF.into()));
    }

    /// App memory key: process name, plus the website for browsers (from the
    /// address bar).
    fn app_key(&self, window: &crate::platform::Window, snap: &crate::platform::WindowSnapshot) -> String {
        let process = self.backend.process_name(window);
        fn find_address(n: &wingsuit_core::UiNode) -> Option<usize> {
            let name = n.name.to_lowercase();
            if n.role == "Edit" && (name.contains("address") || name.contains("indirizzo") || name.contains("search or enter")) {
                return Some(n.id);
            }
            n.children.iter().find_map(find_address)
        }
        let address = find_address(&snap.snapshot.root).and_then(|id| self.backend.element_value(snap, id));
        crate::memory::app_key(&process, &snap.snapshot.window_title, address.as_deref())
    }

    /// Run a plan made without a model (reflex or decision model).
    /// Returns when the first action ran and whether all of them succeeded.
    fn run_plan(&self, snap: &crate::platform::WindowSnapshot, plan: &wingsuit_core::reflex::Plan, t0: Instant) -> (Option<Instant>, bool) {
        let ms = |t: Instant| t.saturating_duration_since(t0).as_millis();
        let mut first = None;
        let mut ok = true;
        for a in &plan.actions {
            let id = a.target().and_then(|t| snap.snapshot.resolve(t).ok()).map(|r| r.id);
            if let Some(n) = id.and_then(|i| snap.snapshot.find(i)) {
                self.look(n.rect);
            }
            if win::ends_wingsuit(&self.backend, snap, a, id, None) {
                log!("[end+{:>4} ms]   x {} (refused: it would quit Wingsuit itself)", ms(Instant::now()), short_action(a));
                self.say_cant_quit();
                ok = false;
                break;
            }
            first.get_or_insert(Instant::now());
            if self.agent.dry_run {
                continue;
            }
            // A reflex's pixel action (the wheel) is in the window's own
            // pixels: a frame of the window at 1:1, with no image.
            let win = snap.snapshot.root.rect;
            let frame = (!win.is_empty()).then(|| wingsuit_core::vision::Frame {
                png: std::sync::Arc::from(Vec::new()),
                rgb: None,
                width: (win.right - win.left) as u32,
                height: (win.bottom - win.top) as u32,
                screen: win,
            });
            let result = if pixel_of(a).is_some() { self.backend.execute_with(snap, a, id, frame.as_ref()) } else { self.backend.execute(snap, a, id) };
            match result {
                // "turn on Wi-Fi" when it's already on: the reflex says so instead of clicking.
                Ok(Outcome::Say(t)) => {
                    log!("wingsuit: {t}");
                    emit(AgentEvent::Say(t));
                }
                Ok(_) => {}
                Err(e) => {
                    ok = false;
                    log!("[end+{:>4} ms]   x {e:#}", ms(Instant::now()));
                }
            }
        }
        (first, ok)
    }

    /// The start of a brain's first message for an instruction: what to do,
    /// notes from memory, and which windows are open.
    fn intro(&mut self, text: &str, snap: &Snapshot, open_windows: &[String], app: &str) -> String {
        let mut m = String::new();
        if std::mem::take(&mut self.spec_discarded) {
            m.push_str("(Your previous Instruction was an unfinished live transcript: it was NOT carried out. Ignore it; this is the real one.)\n");
        }
        m.push_str(&format!("Instruction: {text}\n"));
        m.push_str(&answers_note(&self.answers));
        if self.heard_unaddressed {
            m.push_str(&unaddressed_note(self.recent.back().map(|(_, r)| r.as_str())));
        }
        // (Wingsuit's own windows aren't in the list.)
        let others: Vec<String> = open_windows
            .iter()
            .filter(|t| *t != &snap.window_title && !t.is_empty())
            .take(15)
            .cloned()
            .collect();
        if self.agent.memory
            && let Some(recall) = self.memory.recall(app, &with_answers(text, &self.answers))
        {
            m.push_str(&recall);
            m.push('\n');
        }
        m.push_str(&format!(
            "You are in the window \"{}\". Other open windows: {}. To use another app: switch_to \"<window title>\" or open_app <app name>.\n",
            snap.window_title,
            if others.is_empty() { "none".to_string() } else { others.iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(", ") }
        ));
        m
    }

    /// What a brain hears of earlier commands with its first message of this
    /// one: all of `recent` when its session is fresh (`all`), else the ones
    /// handled since its last turn (`told`) by the other brains, which its
    /// kept session never saw: without them "make an integral" after "log of
    /// x" went to the x² it had typed itself.
    fn recap(&self, told: u64, all: bool) -> Option<String> {
        recap(&self.recent, self.commands, told, all)
    }

    /// Whether every field's text is shown for this instruction.
    fn reads_all(&self, text: &str) -> bool {
        match self.agent.field_text {
            crate::config::FieldTextMode::All => true,
            crate::config::FieldTextMode::Focused => false,
            crate::config::FieldTextMode::Auto => wingsuit_core::ui::task_reads_text(text),
        }
    }

    /// Where the last action in this conversation landed, in `f`'s pixels.
    fn anchor_note(&self, f: &Frame) -> Option<String> {
        let (sx, sy) = self.last_point.get()?;
        let (sw, sh) = ((f.screen.right - f.screen.left).max(1) as f32, (f.screen.bottom - f.screen.top).max(1) as f32);
        let (x, y) = ((sx - f.screen.left) as f32 * f.width as f32 / sw, (sy - f.screen.top) as f32 * f.height as f32 / sh);
        ((0.0..f.width as f32).contains(&x) && (0.0..f.height as f32).contains(&y)).then(|| {
            format!(
                "\nThe last thing you acted on in this conversation is at ({x:.0}, {y:.0}) in this screenshot: that's what \"it\", \"there\" or \"above/below/next to it\" refer to. y grows downwards (above = smaller y)."
            )
        })
    }

    /// Start the vision brain on the instruction alongside the fast brain's
    /// first step (see [`VisionAhead`]). Same first message as a handover
    /// without a quicker assistant's notes.
    async fn start_vision_ahead(&mut self, text: &str, snap: &Snapshot, open_windows: &[String], app: &str, read_all: bool, t0: Instant) {
        if self.vision.is_none() || self.agent.dry_run {
            return;
        }
        let Ok(f) = screenshot(snap) else { return };
        let keep_session = self.last_command_end.is_some_and(|t| t.elapsed() < FOLLOW_UP) && !self.recent.is_empty();
        // (intro() hands the fast brain a note once; keep it for the fast brain.)
        let discarded = self.spec_discarded;
        let mut m = self.intro(text, snap, open_windows, app);
        self.spec_discarded = discarded;
        let anchor = self.anchor_note(&f);
        let commands = self.commands;
        let v = self.vision.as_mut().expect("vision");
        v.maybe_rotate(!keep_session).await;
        let (told, fresh) = (v.told, v.last_turn.is_none());
        v.told = commands;
        if let Some(recap) = recap(&self.recent, commands, told, fresh) {
            m.push_str(&recap);
        }
        let opts = RenderOptions { field_text: if read_all { wingsuit_core::FieldText::All } else { wingsuit_core::FieldText::Focused }, ..Default::default() };
        v.fields = (Vec::new(), read_all);
        v.screen = Some(snap.clone());
        m.push_str(&format!("Current snapshot:\n{}", snap.render(opts)));
        m.push_str(&format!("\nScreenshot attached: {}x{} px of the window. Pixel actions use these coordinates.{}", f.width, f.height, grid_note()));
        if let Some(a) = anchor {
            m.push_str(&a);
        }
        let (rx, done) = v.send(m, Some(f.png.clone()));
        log!("[end+{:>4} ms]   it sounds visual: the vision brain starts too, in case the fast one hands over", Instant::now().saturating_duration_since(t0).as_millis());
        self.vision_ahead = Some(VisionAhead { rx, done, frame: f, started: Instant::now() });
    }

    /// Stop an unused vision look-ahead and start that brain over (its history
    /// has a turn that never happened).
    async fn drop_vision_ahead(&mut self) {
        let Some(a) = self.vision_ahead.take() else { return };
        let Some(v) = self.vision.as_mut() else { return };
        v.interrupter.interrupt().await;
        if let Ok(Ok(r)) = a.done.await {
            self.total.add(&r.usage);
            v.record(&r.usage);
        }
        v.maybe_rotate(true).await;
    }

    /// Someone is talking or a command is starting: bring the backup session
    /// back if it idled off (it starts in the background, ~1-2 s).
    pub(crate) async fn backup_wake(&mut self) {
        let idle = self.last_activity.elapsed();
        self.last_activity = Instant::now();
        // (Finished, so awaiting it doesn't wait.)
        if let Some(h) = self.backup_starting.take_if(|h| h.is_finished()) {
            match h.await {
                Ok(Ok(b)) => self.backup = Some(b),
                Ok(Err(e)) => log!("(backup session didn't start: {e:#})"),
                Err(e) => log!("(backup session didn't start: {e})"),
            }
        }
        if self.backup.is_none()
            && self.backup_starting.is_none()
            && let Some((m, s, e)) = self.backup_spec.clone()
        {
            log!("(backup session: starting again after {} min idle)", idle.as_secs() / 60);
            self.backup_starting = Some(tokio::spawn(Brain::start("fast", m, s, e, 12_000, FAST_THINKING_CAP)));
        }
    }

    /// Shut the backup session down after a long quiet spell.
    pub(crate) fn backup_idle(&mut self) {
        if self.backup.is_some() && self.last_activity.elapsed() > backup_idle_after() {
            self.backup = None;
            log!("(backup session off: idle for {} min)", self.last_activity.elapsed().as_secs() / 60);
        }
        // A paused watcher still makes the app raise events: let it go too.
        if self.watcher.is_some() && self.last_activity.elapsed() > WATCHER_IDLE {
            self.watcher = None;
        }
    }

    /// Make sure UI events of `window` are coming in: reuse the watcher kept
    /// from an earlier command (dropping what queued up), or subscribe anew
    /// (~150 ms) if the window changed or closed.
    fn watch(&mut self, window: &crate::platform::Window, t0: Instant) {
        let ms = Instant::now().saturating_duration_since(t0).as_millis();
        if let Some(w) = self.watcher.as_ref().filter(|w| w.watches(window)) {
            if !w.is_active() {
                let stale = w.resume();
                log!("[end+{ms:>4} ms]   events: reused the window's subscription (0 ms, {stale} stale dropped)");
            }
            return;
        }
        // (The old one goes first: its handlers are removed on drop.)
        self.watcher = None;
        let started = Instant::now();
        match Watcher::start(window) {
            Ok(w) => {
                self.watcher = Some(w);
                log!("[end+{ms:>4} ms]   events: subscribed in {} ms", started.elapsed().as_millis());
            }
            Err(e) => log!("[end+{ms:>4} ms]   events: unavailable ({e:#}, {} ms)", started.elapsed().as_millis()),
        }
    }

    /// Count the tokens of a raced step's losing turn once it has stopped.
    fn count_backup_loser(&mut self) {
        let Some(mut d) = self.backup_loser.take() else { return };
        match d.try_recv() {
            Ok(Ok(r)) => self.total.add(&r.usage),
            Ok(Err(_)) | Err(oneshot::error::TryRecvError::Closed) => {}
            Err(oneshot::error::TryRecvError::Empty) => self.backup_loser = Some(d),
        }
    }

    /// Wait for the fast brain's first chunk. If it's late, send `message` to
    /// the backup session too (both are fresh, so it has the same context) and
    /// go on with whichever answers first; the loser is stopped and restarted
    /// fresh as the next backup. Returns the stream to read and its first chunk.
    async fn first_chunk(
        &mut self,
        mut rx: mpsc::UnboundedReceiver<String>,
        done: oneshot::Receiver<Result<TurnResult>>,
        message: String,
        t0: Instant,
    ) -> (mpsc::UnboundedReceiver<String>, oneshot::Receiver<Result<TurnResult>>, Option<String>) {
        let ms = || Instant::now().saturating_duration_since(t0).as_millis();
        // (WINGSUIT_BACKUP_AFTER_MS overrides it, e.g. to test the race.)
        let after = std::env::var("WINGSUIT_BACKUP_AFTER_MS").ok().and_then(|v| v.parse().ok()).map_or(BACKUP_AFTER, Duration::from_millis);
        let late = tokio::time::sleep(after);
        tokio::pin!(late);
        loop {
            tokio::select! {
                c = rx.recv() => return (rx, done, c),
                _ = &mut late => break,
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    if crate::platform::stop::requested() {
                        return (rx, done, None);
                    }
                }
            }
        }
        let Some(backup) = self.backup.as_ref() else { return (rx, done, None) };
        log!("[end+{:>4} ms]   fast: no first token after {} ms: asking the backup session too", ms(), after.as_millis());
        let (mut rx2, done2) = backup.send(message, None);
        let (mut main_open, mut backup_open) = (true, true);
        let winner = loop {
            tokio::select! {
                c = rx.recv(), if main_open => match c {
                    Some(c) => break Some((false, c)),
                    None => main_open = false,
                },
                c = rx2.recv(), if backup_open => match c {
                    Some(c) => break Some((true, c)),
                    None => backup_open = false,
                },
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    if crate::platform::stop::requested() {
                        break None;
                    }
                }
            }
            if !main_open && !backup_open {
                break None;
            }
        };
        // The loser's half-finished turn is in its history: start it over.
        let restart = |b: &Brain| {
            let (d, _) = oneshot::channel();
            let _ = b.tx.send(Req::Rotate(d));
        };
        self.count_backup_loser();
        match winner {
            Some((true, c)) => {
                log!("[end+{:>4} ms]   fast: the backup session answered first and takes over", ms());
                self.fast.interrupter.interrupt().await;
                let b = self.backup.as_mut().expect("backup");
                std::mem::swap(&mut self.fast.tx, &mut b.tx);
                std::mem::swap(&mut self.fast.interrupter, &mut b.interrupter);
                restart(b);
                self.backup_loser = Some(done);
                (rx2, done2, Some(c))
            }
            other => {
                let b = self.backup.as_ref().expect("backup");
                b.interrupter.interrupt().await;
                restart(b);
                self.backup_loser = Some(done2);
                (rx, done, other.map(|(_, c)| c))
            }
        }
    }

    /// Start the fast brain's first step on a live transcript that sounds
    /// complete, before the user has finished (the final transcript is ~0.5-
    /// 1.5 s away). The reply is buffered; [`Engine::command`] uses it if the
    /// final words match, else it's thrown away. Not for what a reflex, a
    /// launch or app memory does without a model, nor for vision apps.
    async fn speculate(&mut self, text: &str) {
        self.drop_speculation().await;
        let Ok(window) = win::pick_window(&self.backend, &self.target) else { return };
        let Ok(snap) = self.backend.snapshot(&window) else { return };
        if (!self.agent.no_reflex && (wingsuit_core::reflex::plan(text, &snap.snapshot).is_some() || win::app_launch_target(text).is_some()))
            || blank_main_area(&snap.snapshot)
        {
            log!("[plan ahead] not needed: no model for this (reflex, launch) or a canvas app");
            return;
        }
        let app = self.app_key(&window, &snap);
        if self.agent.memory && (self.memory.start(&app, text).screenshots >= crate::memory::LIKELY || self.memory.replayable(&app, text).is_some()) {
            log!("[plan ahead] not needed: {app} uses vision, or this is replayed from memory");
            return;
        }
        let open_windows = self.backend.window_titles();
        let read_all = self.reads_all(text);
        let mut m = self.intro(text, &snap.snapshot, &open_windows, &app);
        let opts = RenderOptions { field_text: if read_all { wingsuit_core::FieldText::All } else { wingsuit_core::FieldText::Focused }, ..Default::default() };
        self.fast.maybe_rotate(false).await;
        let fields_key = (Vec::new(), read_all);
        let screen = if self.fast.fields != fields_key {
            self.fast.fields = fields_key;
            self.fast.screen = Some(snap.snapshot.clone());
            format!("Current snapshot:\n{}", snap.snapshot.render(opts))
        } else {
            self.fast.screen_message(&snap.snapshot, &opts).unwrap_or_else(|| "(The screen is unchanged since the last snapshot.)".into())
        };
        m.push_str(&screen);
        let (rx, done) = self.fast.send(m, None);
        log!("[plan ahead] on \"{text}\"");
        self.spec = Some(Speculation { text: text.to_string(), rx, done, started: Instant::now() });
    }

    /// Throw away an unused speculation: stop its turn, count its tokens, and
    /// tell the fast brain next time that it was never carried out.
    async fn drop_speculation(&mut self) {
        let Some(s) = self.spec.take() else { return };
        self.fast.interrupter.interrupt().await;
        if let Ok(Ok(r)) = s.done.await {
            self.total.add(&r.usage);
            self.fast.record(&r.usage);
        }
        self.spec_discarded = true;
        log!("[plan ahead] dropped (\"{}\" wasn't the final instruction)", s.text);
    }

    /// Whether `window` is the app called `name` ("chrome", "calculator"):
    /// its title or its executable says so.
    fn window_is_app(&self, window: &crate::platform::Window, name: &str) -> bool {
        let name = name.to_lowercase();
        let words: Vec<&str> = name.split_whitespace().filter(|w| w.len() > 2).collect();
        if words.is_empty() {
            return false;
        }
        let title = window.get_name().unwrap_or_default().to_lowercase();
        let exe = self.backend.process_name(window);
        words.iter().all(|w| title.contains(w)) || words.iter().any(|w| exe.contains(w))
    }

    fn look(&self, rect: Rect) {
        if let (Some(o), false) = (&self.overlay, rect.is_empty()) {
            let (x, y) = rect.center();
            o.look_at(x, y);
        }
    }

    fn look_point(&self, p: (i32, i32)) {
        if let Some(o) = &self.overlay {
            o.look_at(p.0, p.1);
        }
    }

    /// Carry out one instruction. `voice` lets the user interrupt by talking.
    pub(crate) async fn command(&mut self, text: &str, t0: Instant, voice: Option<(&mut mpsc::UnboundedReceiver<Voice>, &mut VecDeque<Voice>)>) -> Result<CommandReport> {
        self.commands += 1;
        BUSY.store(true, std::sync::atomic::Ordering::SeqCst);
        self.backup_wake().await;
        let r = self.command_inner(text, t0, voice).await;
        // Kept for the next command in this window, quiet until then.
        if let Some(w) = &self.watcher {
            w.pause();
        }
        self.last_activity = Instant::now();
        // Planned ahead but not used (a reflex did it, or it didn't match).
        self.drop_speculation().await;
        self.drop_vision_ahead().await;
        self.count_backup_loser();
        self.last_command_end = Some(Instant::now());
        // (A question asked mid-reply, then interrupted, left it set.)
        EXPECT_REPLY.store(false, std::sync::atomic::Ordering::SeqCst);
        crate::platform::stop::set_answering(false);
        BUSY.store(false, std::sync::atomic::Ordering::SeqCst);
        // Keep the conversation open for a follow-up without the wake phrase,
        // unless what we heard wasn't for us: then a video talking on can't
        // keep it open forever.
        if r.as_ref().is_ok_and(|rep| rep.outcome.contains(wingsuit_core::action::IGNORED)) {
            log!("   not an instruction: the next one needs the wake phrase");
            close_follow_up();
        } else {
            open_follow_up();
        }
        r
    }

    async fn command_inner(&mut self, text: &str, t0: Instant, mut voice: Option<(&mut mpsc::UnboundedReceiver<Voice>, &mut VecDeque<Voice>)>) -> Result<CommandReport> {
        let ms = |t: Instant| t.saturating_duration_since(t0).as_millis();
        let usage_before = self.total.clone();
        let report = |path: &'static str, first: Option<Instant>, finished: bool, outcome: &str, usage: Usage, steps: Vec<String>| CommandReport {
            path,
            first_action_ms: first.map(|t| t.saturating_duration_since(t0).as_millis() as u64),
            total_ms: t0.elapsed().as_millis() as u64,
            finished,
            outcome: outcome.to_string(),
            usage,
            steps,
            ..Default::default()
        };
        crate::platform::stop::reset();
        self.answers.clear();
        emit(AgentEvent::Working(text.to_string()));
        let phase = Instant::now();
        let mut window = win::pick_window(&self.backend, &self.target)?;
        let t_pick = phase.elapsed().as_millis();
        // The open windows' titles, from Win32 (~1 ms). Reading the windows
        // themselves (a UI Automation call each, 12 ms median but 400+ ms when
        // an app is slow) only happens when the instruction names one.
        let open_windows = self.backend.window_titles();
        let t_scan = phase.elapsed().as_millis() - t_pick;
        // "Open a new Chrome tab" while another app is in front: go to Chrome first.
        if self.target.window.is_none() {
            let current = window.get_name().unwrap_or_default();
            if win::mentions_window_title(text, &current, &open_windows)
                && let Some(w) = win::mentioned_window(text, &current, &self.backend.top_level_windows().unwrap_or_default())
                && self.backend.activate(&w).is_ok()
            {
                log!("[end+{:>4} ms] switched to \"{}\" (named in the instruction)", ms(Instant::now()), w.get_name().unwrap_or_default());
                window = w;
                std::thread::sleep(Duration::from_millis(150));
            }
        }
        let t_snap0 = phase.elapsed().as_millis();
        let mut snap = self.backend.snapshot(&window)?;
        let t_snap = phase.elapsed().as_millis() - t_snap0;
        // UI events are only needed to verify a model's steps: subscribed (or
        // the kept subscription resumed) once the model is asked, so the
        // no-model paths below never wait for it (see `watch`).
        // Which app (or website) this is, for app memory.
        // (Updated when the command moves to another app: what it learns there
        // is about that app. "Pause the video" was filed under Finder, which
        // was then marked as needing vision.)
        let mut app = self.app_key(&window, &snap);
        let mut app_moved = false;
        log!(
            "[end+{:>4} ms]   ready to plan (window {t_pick} ms, window titles {t_scan} ms, snapshot of {} elements {t_snap} ms, events later)",
            ms(Instant::now()),
            snap.snapshot.node_count
        );

        // Heard without the wake phrase and more than a few words: let the model
        // decide whether it was meant for us before anything runs.
        let reflex_ok = !self.heard_unaddressed || text.split_whitespace().count() <= UNADDRESSED_REFLEX_WORDS;
        // 0. "Open Chrome" when Chrome is what's in front (switched to above, or
        // already there): nothing to do. Without this the reflex layer clicked
        // the element named like the app: Chrome's three-dots menu is "Chrome".
        if !self.agent.no_reflex
            && reflex_ok
            && let Some(name) = win::app_launch_target(text)
            && self.window_is_app(&window, &name)
        {
            log!("[end+{:>4} ms] {name} is already in front: done (no model)", ms(Instant::now()));
            emit(AgentEvent::Finished { finished: true, stopped: false });
            return Ok(report("launch", Some(Instant::now()), true, "done", Usage::default(), vec![format!("switch_to {name}")]));
        }

        // 1. Reflex layer. "Open X" is for launching an app, unless no app is
        // called X: then it's something on screen ("apri Rendimento", a page
        // in Search Console's sidebar, went to open_app with a guessed name).
        if !self.agent.no_reflex
            && reflex_ok
            && reflex_before_launch(text, |name| crate::platform::apps::find(name).is_some())
            && let Some(plan) = wingsuit_core::reflex::plan(text, &snap.snapshot)
        {
            log!("[end+{:>4} ms] reflex: {} (no model)", ms(Instant::now()), plan.summary);
            let (first, ok) = self.run_plan(&snap, &plan, t0);
            log!("[end+{:>4} ms] done (0 tokens)", ms(Instant::now()));
            emit(AgentEvent::Finished { finished: true, stopped: false });
            return Ok(report("reflex", first, ok, if ok { "done" } else { "an action failed" }, Usage::default(), vec![plan.summary.clone()]));
        }

        // 1b. "Open Chrome": launch the app directly, no model.
        if !self.agent.no_reflex
            && reflex_ok
            && let Some(name) = win::app_launch_target(text)
            && crate::platform::apps::find(&name).is_some()
        {
            match self.backend.open_app(&name) {
                Ok((app, w)) => {
                    let opened = Instant::now();
                    log!("[end+{:>4} ms] reflex: opened {app} (no model)", ms(Instant::now()));
                    emit(AgentEvent::Acting(format!("opened {app}")));
                    if let Ok(s) = self.backend.snapshot(&w)
                        && let Some(r) = win::focused_rect(&s.snapshot.root)
                    {
                        self.look(r);
                    }
                    emit(AgentEvent::Finished { finished: true, stopped: false });
                    return Ok(report("launch", Some(opened), true, "done", Usage::default(), vec![format!("open_app {app}")]));
                }
                Err(e) => log!("[end+{:>4} ms] couldn't open {name}: {e:#}", ms(Instant::now())),
            }
        }

        // 1c. Done this before? Replay what worked, by element name, no model.
        if self.agent.memory
            && !self.agent.dry_run
            && let Some(steps) = self.memory.replayable(&app, text)
        {
            let mut first = None;
            match self.replay(&steps, &mut window, t0, &mut first) {
                Ok(()) => {
                    log!("[end+{:>4} ms] replayed from memory ({} steps, no model)", ms(Instant::now()), steps.len());
                    emit(AgentEvent::Finished { finished: true, stopped: false });
                    return Ok(report("replay", first, true, "done", Usage::default(), steps));
                }
                Err(e) => {
                    log!("[end+{:>4} ms] replay didn't fit ({e}); asking the model", ms(Instant::now()));
                    snap = self.backend.snapshot(&window)?;
                }
            }
        }

        // 2. Fast brain, then the smart one if needed. A window whose main
        // area is blank to the accessibility tree (canvas, game, 3D view) goes
        // straight to the smart brain.
        // (Not for browsers/Electron apps: their own controls are readable, so the
        // fast brain tries first and escalates by itself if the page needs vision.)
        let chromium = window.get_classname().is_ok_and(|c| c.starts_with("Chrome_WidgetWin"));
        let mut smart = !chromium && blank_main_area(&snap.snapshot);
        // How often commands like this one were handed over here (memory):
        // likely enough, and they start a rung higher.
        let odds = self.agent.memory.then(|| self.memory.start(&app, text));
        let (mut skipped_fast, mut skipped_vision) = (false, false);
        if smart {
            log!("[end+{:>4} ms]   the window's main area is custom-drawn: using the smart brain (vision)", ms(Instant::now()));
        } else if let Some(o) = odds.filter(|o| o.screenshots >= crate::memory::LIKELY) {
            log!("[end+{:>4} ms]   in {app}, commands like this needed screenshots ({:.0}%): starting with them", ms(Instant::now()), o.screenshots * 100.0);
            smart = true;
            skipped_fast = true;
        }
        let drawing = is_drawing(text);
        self.fast.restore_cap();
        self.smart.restore_cap();
        if let Some(v) = &mut self.vision {
            v.restore_cap();
        }
        // With screenshots: the vision brain first, the smart one when it's
        // stuck, asks for it, or there is no vision brain.
        let reasoning = needs_reasoning(text);
        let mut heavy = self.vision.is_none() || reasoning;
        if smart
            && !heavy
            && let Some(o) = odds.filter(|o| o.smart >= crate::memory::LIKELY)
        {
            log!("[end+{:>4} ms]   in {app}, the vision brain handed commands like this over ({:.0}%): the smart brain starts", ms(Instant::now()), o.smart * 100.0);
            heavy = true;
            skipped_vision = true;
        }
        if heavy && self.vision.is_some() && smart {
            log!("[end+{:>4} ms]   it needs reasoning: the smart brain starts (not the vision one)", ms(Instant::now()));
        }
        // Drawing: the smart brain with screenshots from the first step.
        if drawing && !(smart && heavy) {
            log!("[end+{:>4} ms]   it's a drawing: the smart brain starts, with screenshots", ms(Instant::now()));
            smart = true;
            heavy = true;
        }
        // An app that wasn't there gets one more turn of the same brain: it
        // should tell the user (or ask), not hand over to a costlier one.
        let mut open_failed = false;
        // Same for a refused ignore: the brain that heard it says what it can't do.
        let mut ignore_refused = false;
        let (mut vision_steps, mut heavy_steps) = (0usize, 0usize);
        let mut vision_stalled = false;
        // Where the last step's pixel actions hit (only when that step had no
        // tree actions), and whether the next screenshot showed no change.
        let mut last_points: Vec<(f32, f32)> = Vec::new();
        let mut screen_unchanged = false;
        // The smart brain needed pixel actions (the tree doesn't show this
        // app's content).
        let mut pixels = false;
        // The done was checked once against the limits the user set
        // ("without hints").
        let mut limits_checked = false;
        // The last step did nothing (no action ran): the screen is as before,
        // so the next smart step reuses the last screenshot instead of sending
        // (and paying for) a new one.
        let mut nothing_done = false;
        let mut last_frame: Option<Frame> = None;
        let mut summary: Option<String> = None;
        let mut overthinks = 0usize;
        let mut expanded: HashSet<usize> = HashSet::new();
        // Text fields shown in full (`read`), and whether every field's text is
        // shown: from the start for instructions about text, or when asked.
        let mut read: HashSet<usize> = HashSet::new();
        let mut read_all = self.reads_all(text);
        if read_all && self.agent.field_text == crate::config::FieldTextMode::Auto {
            log!("[end+{:>4} ms]   the instruction is about text: showing every field's text", ms(Instant::now()));
        }
        let mut want_look = false;
        let mut history: Vec<String> = Vec::new();
        let mut first_action: Option<Instant> = None;
        let mut finished = false;
        let mut fast_steps = 0usize;
        let max_steps = self.agent.max_steps.max(1);
        let max_smart = self.agent.max_smart_steps;
        let mut smart_steps = 0usize;
        let mut step_log: Vec<String> = Vec::new();

        let mut stopped = false;
        let mut blocked: Option<String> = None;
        // A done's quoted claims were checked once already this command.
        let mut done_checked = false;
        // Everything typed in this command (earlier steps).
        let mut typed_all: Vec<String> = Vec::new();
        // Did the last fast step get anything done?
        let mut fast_progress = true;
        // The fast brain gets one retry after a garbage reply; `fast_fresh`
        // makes the next message a first one (the session was rotated).
        let (mut fast_retried, mut fast_fresh) = (false, false);
        loop {
            if crate::platform::stop::requested() {
                stopped = true;
                break;
            }
            // Escalation rules.
            // Escalate when the fast brain stalls (a step that achieved nothing), or
            // at its step limit; not just because the task has many parts.
            if !smart && fast_steps > 0 && (!fast_progress || fast_steps >= max_steps) {
                log!("[end+{:>4} ms]   quick steps aren't getting there: switching to the smart brain", ms(Instant::now()));
                smart = true;
            }
            if smart && !heavy && vision_steps > 0 && (vision_stalled || vision_steps >= MAX_VISION_STEPS) {
                log!("[end+{:>4} ms]   the vision brain isn't getting there: switching to the smart brain", ms(Instant::now()));
                heavy = true;
            }
            if smart && smart_steps >= max_smart {
                log!("[end+{:>4} ms]   stopped after {smart_steps} smart steps", ms(Instant::now()));
                break;
            }
            let brain_name = self.brain(smart, heavy).name;
            if brain_name == "smart"
                && smart_escalated(reasoning || skipped_vision, fast_steps, vision_steps)
                && self.smart.raise_cap(ESCALATED_SMART_THINKING_CAP)
            {
                log!("[end+{:>4} ms]   escalated: the smart brain may think up to {ESCALATED_SMART_THINKING_CAP} tokens a turn for this command", ms(Instant::now()));
            }
            let opts = RenderOptions {
                expanded: expanded.clone(),
                read: read.clone(),
                field_text: if read_all { wingsuit_core::FieldText::All } else { wingsuit_core::FieldText::Focused },
                ..Default::default()
            };
            // Which fields show their text: when that changes, the brain needs the
            // whole screen again (a change list compares like with like).
            let fields_key = {
                let mut ids: Vec<usize> = read.iter().copied().collect();
                ids.sort_unstable();
                (ids, read_all)
            };

            // Compose the message.
            // Past its budget mid-command, the smart brain continues in a fresh
            // session with a recap of the steps so far.
            let own_steps = match (smart, heavy) {
                (false, _) => fast_steps,
                (true, false) => vision_steps,
                (true, true) => heavy_steps,
            };
            let restart = smart && own_steps > 0 && self.brain(smart, heavy).over_budget();
            if restart {
                log!("[end+{:>4} ms]   {brain_name} brain: fresh session ({} tokens of history)", ms(Instant::now()), self.brain(smart, heavy).context);
            }
            let first_for_brain = own_steps == 0 || restart || (!smart && fast_fresh);
            if !smart {
                fast_fresh = false;
            }
            let mut frame: Option<Frame> = None;
            let mut send_image = false;
            // A close-up sent instead of the screenshot (frame stays the last
            // screenshot: pixel actions use its coordinates).
            let mut zoom_png: Option<Arc<[u8]>> = None;
            // The fast brain's first step may already be under way: started on
            // the live transcript before the user finished (same words) .
            let planned = if !smart && fast_steps == 0 {
                match self.spec.take() {
                    Some(s) if same_words(&s.text, text) && !self.heard_unaddressed => Some(s),
                    Some(s) => {
                        self.spec = Some(s);
                        self.drop_speculation().await;
                        None
                    }
                    None => None,
                }
            } else {
                None
            };
            // The vision brain may already be on it (started with the fast one):
            // usable if the fast brain handed over without doing anything.
            let ahead = if smart && !heavy && vision_steps == 0 && !restart {
                match self.vision_ahead.take() {
                    Some(a) if first_action.is_none() => Some(a),
                    Some(a) => {
                        self.vision_ahead = Some(a);
                        self.drop_vision_ahead().await;
                        None
                    }
                    None => None,
                }
            } else {
                None
            };
            let planned = planned.map(Ok).or(ahead.map(Err));
            // Within a conversation the smart/vision brain keeps its session: it
            // remembers what it just did and saw ("now the one above it").
            let keep_session = self.last_command_end.is_some_and(|t| t.elapsed() < FOLLOW_UP) && !self.recent.is_empty();
            if first_for_brain && planned.is_none() {
                self.brain_mut(smart, heavy).maybe_rotate(smart && !keep_session).await;
            }
            let fresh_session = self.brain(smart, heavy).last_turn.is_none();
            let intro = if first_for_brain && planned.is_none() { self.intro(text, &snap.snapshot, &open_windows, &app) } else { String::new() };
            let message = if planned.is_some() {
                String::new()
            } else {
                let brain = self.brain_mut(smart, heavy);
                let fields_changed = brain.fields != fields_key;
                brain.fields = fields_key.clone();
                let screen = if expanded.is_empty() && !fields_changed {
                    brain.screen_message(&snap.snapshot, &opts).unwrap_or_else(|| "(The screen is unchanged since the last snapshot.)".into())
                } else {
                    brain.screen = Some(snap.snapshot.clone());
                    format!("Current snapshot:\n{}", snap.snapshot.render(opts.clone()))
                };
                let mut m = String::new();
                if first_for_brain {
                    m.push_str(&intro);
                    // (A restart already has this command's steps; the fast
                    // brain gets no recap in a fresh session, only what it
                    // missed in a kept one.)
                    let commands = self.commands;
                    let told = std::mem::replace(&mut self.brain_mut(smart, heavy).told, commands);
                    if !restart
                        && (smart || !fresh_session)
                        && let Some(recap) = self.recap(told, fresh_session)
                    {
                        m.push_str(&recap);
                    }
                    if smart && !history.is_empty() {
                        if restart {
                            m.push_str(&format!("You already worked on this instruction (earlier screenshots are gone). Steps so far:\n{}\n", history.join("\n")));
                        } else {
                            let how = if vision_steps > 0 { "it could see the screen too, but didn't get there" } else { "without seeing the screen" };
                            m.push_str(&format!(
                                "A quicker assistant already tried ({how}):\n{}\nSome of it may have worked: check the screen before redoing a step, and never repeat one that adds, saves, sends, posts or toggles something unless you can see it didn't take.\n",
                                history.join("\n")
                            ));
                        }
                    }
                } else {
                    m.push_str(&format!("Result of your last actions:\n{}\n", if step_log.is_empty() { "(no actions)".into() } else { step_log.join("\n") }));
                }
                m.push_str(&screen);
                if smart && !first_for_brain && nothing_done && !want_look && last_frame.is_some() {
                    frame = last_frame.clone();
                    m.push_str("\nNothing was done, so the screen is as in the last screenshot (no new one attached; pixel actions still use its coordinates). Reply with action lines now.");
                } else if let Some((zx, zy)) = self.zoom_at.take().filter(|_| want_look && last_frame.is_some()) {
                    let lf = last_frame.clone().expect("last frame");
                    match vision::zoom(&lf, zx, zy) {
                        Ok(png) => {
                            m.push_str(&format!(
                                "\nAttached: a close-up of the last screenshot around ({zx:.0}, {zy:.0}), at full screen resolution. Its fine grid (every {} px) is labelled in the LAST SCREENSHOT's coordinates: pixel actions still use those (read the exact position off the labels).",
                                vision::ZOOM_GRID_STEP
                            ));
                            frame = Some(lf);
                            zoom_png = Some(png.into());
                            send_image = true;
                        }
                        Err(e) => m.push_str(&format!("\n(No close-up: {e:#})")),
                    }
                } else if smart || want_look {
                    match screenshot(&snap.snapshot) {
                        Ok(f) => {
                            // Did the last pixel actions change anything? A miss
                            // changes nothing (but the agent cursor, ignored).
                            screen_unchanged = false;
                            if let Some(prev) = last_frame.as_ref().filter(|_| !last_points.is_empty()) {
                                let scale = f.width as f32 / (f.screen.right - f.screen.left).max(1) as f32;
                                if let Some(n) = crate::framediff::changed_pixels(prev, &f, &last_points, CURSOR_RADIUS * scale)
                                    && n < crate::framediff::UNCHANGED_BELOW
                                {
                                    screen_unchanged = true;
                                    if let Some(dir) = std::env::var_os("WINGSUIT_DEBUG_FRAMES") {
                                        let dir = std::path::PathBuf::from(dir);
                                        let _ = std::fs::write(dir.join("before.png"), &prev.png);
                                        let _ = std::fs::write(dir.join("after.png"), &f.png);
                                    }
                                    log!("[end+{:>4} ms]   the screen didn't change after the last pixel actions ({n} px): a click probably missed", ms(Instant::now()));
                                    m.push_str("\nNote: nothing on screen changed after your last pixel actions, so a click probably missed its target. Aim at the centre of the target and try again; never reply done for an action that had no visible effect.");
                                }
                            }
                            last_points.clear();
                            m.push_str(&format!("\nScreenshot attached: {}x{} px of the window. Pixel actions use these coordinates.{}", f.width, f.height, grid_note()));
                            // A fresh session doesn't know where "it" is: say where
                            // the last action landed, in this screenshot's pixels.
                            if first_for_brain && let Some(note) = self.anchor_note(&f) {
                                m.push_str(&note);
                            }
                            frame = Some(f);
                            last_frame = frame.clone();
                            send_image = true;
                        }
                        Err(e) => m.push_str(&format!("\n(No screenshot: {e:#})")),
                    }
                }
                if !first_for_brain {
                    m.push_str("\nContinue the instruction, or reply done if it is complete.");
                }
                // The fast brain's last step before the smart one takes over: a
                // step that reaches the goal should say so (expect/done) instead of
                // leaving the smart brain a paid turn just to confirm it.
                if !smart && fast_steps + 1 == max_steps {
                    m.push_str("\nThis is your last quick step: if these actions complete the instruction, end with expect <text that will appear> (or done); if you can't finish it, reply escalate.");
                }
                m
            };
            want_look = false;
            step_log.clear();

            // Raced against the backup session if late: only a fresh session's
            // first message (the backup has no history).
            let race = (!smart && planned.is_none() && fresh_session && self.backup.is_some()).then(|| message.clone());
            let (rx, done_rx) = match planned {
                Some(Ok(p)) => {
                    log!("[end+{:>4} ms]   using the first step planned ahead (started {} ms ago, before you finished)", ms(Instant::now()), p.started.elapsed().as_millis());
                    (p.rx, p.done)
                }
                Some(Err(a)) => {
                    log!("[end+{:>4} ms]   the vision brain is already on it (started {} ms ago)", ms(Instant::now()), a.started.elapsed().as_millis());
                    frame = Some(a.frame.clone());
                    last_frame = Some(a.frame);
                    (a.rx, a.done)
                }
                None => self.brain(smart, heavy).send(message, zoom_png.or_else(|| frame.as_ref().filter(|_| send_image).map(|f| f.png.clone()))),
            };
            // While the model thinks (no action runs before its first line).
            // Once per command; a window switch below subscribes again.
            if fast_steps + smart_steps == 0 {
                self.watch(&window, t0);
            }
            if smart {
                smart_steps += 1;
                if heavy {
                    heavy_steps += 1;
                } else {
                    vision_steps += 1;
                }
            } else {
                fast_steps += 1;
            }
            if !smart && !heavy && fast_steps == 1 && sounds_visual(text) {
                self.start_vision_ahead(text, &snap.snapshot, &open_windows, &app, read_all, t0).await;
            }
            let (mut rx, done_rx, mut prefetched) = match race {
                Some(m) => self.first_chunk(rx, done_rx, m, t0).await,
                None => (rx, done_rx, None),
            };

            // Stream actions; the user can interrupt by talking.
            let mut pending = String::new();
            let mut expectation: Option<String> = None;
            let mut last_action: Option<Instant> = None;
            let mut done = false;
            let mut escalate = false;
            let mut first_token = true;
            let mut interrupted = false;
            // Watchdog: a reply that rambles without acting costs time and tokens.
            let mut reply_chars = 0usize;
            let mut xml = XmlLines::default();
            let mut rambled = false;
            let mut pending_confirm: Option<(Action, Option<usize>, String)> = None;
            let mut question: Option<String> = None;
            let mut halted = false;
            // (open a new app?, name or window title)
            let mut switch: Option<(bool, String)> = None;
            let mut learned: Vec<String> = Vec::new();
            let mut ignored: Vec<String> = Vec::new();
            let mut points: Vec<(f32, f32)> = Vec::new();
            let mut typed: Vec<String> = Vec::new();
            // The answer to a question (or confirmation) said while the rest of
            // the reply was still streaming.
            let mut early_answer: Option<String> = None;
            loop {
                let tick = tokio::time::sleep(Duration::from_millis(50));
                let chunk = if let Some(c) = prefetched.take() {
                    Some(c)
                } else {
                    match voice.as_mut() {
                        Some((vrx, stash)) => tokio::select! {
                            c = rx.recv() => c,
                            Some(v) = vrx.recv() => {
                                // Talking while it works queues the next instruction;
                                // only "stop"/"cancel"/"fermati" (or Esc) interrupts.
                                if let Voice::Final { text, .. } = &v
                                    && is_stop(text)
                                {
                                    log!("[end+{:>4} ms]   \"{text}\": stopping", ms(Instant::now()));
                                    interrupted = true;
                                    let brain = self.brain(smart, heavy);
                                    brain.interrupter.interrupt().await;
                                    continue;
                                }
                                // Asked something: what's said now is the answer.
                                if question.is_some() || pending_confirm.is_some() {
                                    match v {
                                        Voice::Partial(t, _) => emit(AgentEvent::Partial(t)),
                                        Voice::Final { text, .. } if !text.trim().is_empty() && early_answer.is_none() => {
                                            emit(AgentEvent::Answered(text.clone()));
                                            early_answer = Some(text);
                                        }
                                        _ => {}
                                    }
                                    continue;
                                }
                                if let Voice::Final { text, .. } = &v {
                                    log!("[end+{:>4} ms]   queued: \"{text}\"", ms(Instant::now()));
                                }
                                stash.push_back(v);
                                continue;
                            }
                            // Wake up regularly to check the stop button.
                            _ = tick => Some(TICK.into()),
                        },
                        None => tokio::select! {
                            c = rx.recv() => c,
                            _ = tick => Some(TICK.into()),
                        },
                    }
                };
                if crate::platform::stop::requested() && !interrupted {
                    log!("[end+{:>4} ms]   stopped by you", ms(Instant::now()));
                    interrupted = true;
                    let brain = self.brain(smart, heavy);
                    brain.interrupter.interrupt().await;
                }
                if chunk.as_deref() == Some(TICK) {
                    continue;
                }
                let Some(chunk) = chunk else { break };
                reply_chars += chunk.len();
                if !rambled && !interrupted && step_log.is_empty() && !done && reply_chars > 1200 {
                    rambled = true;
                    log!("[end+{:>4} ms]   {brain_name} is writing prose instead of acting: cutting it off", ms(Instant::now()));
                    let brain = self.brain(smart, heavy);
                    brain.interrupter.interrupt().await;
                }
                // A degenerate loop of invalid or stray lines (seen: 150 bare
                // "click"s, 140 "<br>"s): cut it off, at once when the same
                // stray line repeats.
                let repeating = ignored.len() >= 3 && ignored[ignored.len() - 3..].iter().all(|l| *l == ignored[ignored.len() - 1]);
                // The fast brain writing prose instead of acting (seen: five ": ..."
                // notes over 18 s): three such lines before any action is enough.
                let fast_prose = !smart && step_log.is_empty() && ignored.len() >= 3;
                if !rambled && !interrupted && !done && (repeating || fast_prose || step_log.iter().filter(|l| l.contains(" -> invalid (")).count() + ignored.len() >= MAX_INVALID_LINES) {
                    rambled = true;
                    log!("[end+{:>4} ms]   {brain_name} keeps writing invalid lines: cutting it off", ms(Instant::now()));
                    let brain = self.brain(smart, heavy);
                    brain.interrupter.interrupt().await;
                }
                if first_token {
                    first_token = false;
                    log!("[end+{:>4} ms]   {brain_name}: first token", ms(Instant::now()));
                }
                pending.push_str(&chunk);
                while let Some(pos) = pending.find('\n') {
                    let raw: String = pending.drain(..=pos).collect();
                    if debug_replies() {
                        log!("      raw| {:?}", raw);
                    }
                    let Some(line) = xml.feed(raw.trim()) else { continue };
                    self.handle_line(line.trim(), &snap, frame.as_ref(), t0, &mut StepState {
                        step_log: &mut step_log,
                        expectation: &mut expectation,
                        last_action: &mut last_action,
                        first_action: &mut first_action,
                        done: &mut done,
                        escalate: &mut escalate,
                        want_look: &mut want_look,
                        expanded: &mut expanded,
                    read: &mut read,
                    read_all: &mut read_all,
                        pending_confirm: &mut pending_confirm,
                        question: &mut question,
                        halted: &mut halted,
                        switch: &mut switch,
                        learned: &mut learned,
                        pixels: &mut pixels,
                        ignored: &mut ignored,
                        points: &mut points,
                        typed: &mut typed,
                        summary: &mut summary,
                    });
                }
            }
            let result = match done_rx.await.context("session stopped")? {
                Ok(r) => r,
                Err(e) => {
                    log!("[end+{:>4} ms]   model error: {e:#}", ms(Instant::now()));
                    break;
                }
            };
            // The last line without a newline: a complete action, unless the turn
            // was cut off mid-line ("dr", "click_" were run as actions).
            let tail = xml.feed(pending.trim()).filter(|l| !l.trim().is_empty() && !interrupted && !result.interrupted);
            if let Some(line) = tail {
                self.handle_line(&line, &snap, frame.as_ref(), t0, &mut StepState {
                    step_log: &mut step_log,
                    expectation: &mut expectation,
                    last_action: &mut last_action,
                    first_action: &mut first_action,
                    done: &mut done,
                    escalate: &mut escalate,
                    want_look: &mut want_look,
                    expanded: &mut expanded,
                    read: &mut read,
                    read_all: &mut read_all,
                    pending_confirm: &mut pending_confirm,
                    question: &mut question,
                    halted: &mut halted,
                    switch: &mut switch,
                    learned: &mut learned,
                    pixels: &mut pixels,
                    ignored: &mut ignored,
                    points: &mut points,
                    typed: &mut typed,
                    summary: &mut summary,
                });
            }
            log!("[end+{:>4} ms]   {brain_name} usage: {}", ms(Instant::now()), result.usage);
            self.total.add(&result.usage);
            self.brain_mut(smart, heavy).record(&result.usage);
            // Tree actions move the agent cursor to elements: compare
            // screenshots only after steps that acted by pixels alone.
            let tree_acted = step_log.iter().any(|l| l.ends_with("-> ok") && l.matches(" -> ").count() >= 2);
            // A pixel action ran this step (also next to tree actions: "click
            // the Rectangle tool, drag on the canvas, done").
            let pixel_acted = !points.is_empty();
            last_points = if tree_acted { Vec::new() } else { std::mem::take(&mut points) };
            if self.agent.memory {
                for tip in learned.drain(..) {
                    log!("[end+{:>4} ms]   learned ({app}): {tip}", ms(Instant::now()));
                    self.memory.learn_tip(&app, &tip);
                }
            }
            history.extend(step_log.iter().cloned());
            if !smart {
                // Asking to see more (read, expand) is progress too: the next
                // step has what it asked for.
                fast_progress = step_log.iter().any(|l| l.ends_with("-> ok") || l.ends_with(SHOWN_NEXT));
            }
            if crate::platform::stop::requested() {
                stopped = true;
                break;
            }
            nothing_done = !step_log.iter().any(|l| l.ends_with("-> ok"));
            // The vision brain did nothing useful this step (no action, no look).
            vision_stalled = smart && !heavy && nothing_done && !want_look && !done;
            if step_log.iter().any(|l| l.starts_with("ignore -> FAILED")) && !std::mem::replace(&mut ignore_refused, true) {
                fast_progress = true;
                vision_stalled = false;
            }
            if rambled {
                step_log.push("Your last reply was cut off: long prose or repeated invalid lines. Reply ONLY with valid action lines; think silently.".into());
                if smart {
                    smart_steps = smart_steps.max(1);
                } else if nothing_done && !fast_retried {
                    // A garbage reply (a repetition loop) says nothing about the
                    // task: one more try in a fresh session, without it in the
                    // history, before handing over.
                    fast_retried = true;
                    fast_progress = true;
                    fast_fresh = true;
                    self.fast.maybe_rotate(true).await;
                    log!("[end+{:>4} ms]   fast brain: one more try in a fresh session", ms(Instant::now()));
                }
                continue;
            }
            if result.overthought && !interrupted {
                overthinks += 1;
                // Needing that much thought is the smart brain's job.
                if smart && !heavy {
                    log!("[end+{:>4} ms]   the vision brain needs to think more: switching to the smart brain", ms(Instant::now()));
                    heavy = true;
                    continue;
                }
                let brain = self.brain_mut(smart, heavy);
                log!("[end+{:>4} ms]   {brain_name} thought for over {} tokens without acting: cut off", ms(Instant::now()), brain.current_cap);
                // Twice in one command: this task needs the reasoning.
                if overthinks >= 2 && !brain.cap_lifted {
                    brain.lift_cap();
                }
                step_log.push("Your last reply spent too long thinking and was cut off before acting. Reply now with action lines; keep thinking short and decide one step at a time.".into());
                continue;
            }
            if interrupted || result.interrupted {
                log!("[end+{:>4} ms]   interrupted", ms(Instant::now()));
                break;
            }
            // A risky action waits for the user's OK.
            if let Some((action, id, reason)) = pending_confirm.take() {
                // (Shown and listened for since the line streamed in.)
                let answer = if self.interactive {
                    let again = AgentEvent::Confirm(reason.clone());
                    match early_answer.take() {
                        Some(a) => Some(a),
                        None => match listen_answer(&mut voice, Duration::from_secs(30), &again).await {
                            Answer::Said(a) => Some(a),
                            Answer::Cancelled(how) => {
                                log!("  cancelled ({how})");
                                stopped = true;
                                break;
                            }
                            Answer::Silence => None,
                        },
                    }
                } else {
                    blocked = Some(format!("confirmation: {reason}"));
                    None
                };
                if answer.as_deref().is_some_and(wingsuit_core::safety::is_yes) {
                    log!("  confirmed");
                    match self.backend.execute_with(&snap, &action, id, frame.as_ref()) {
                        Ok(_) => {
                            first_action.get_or_insert(Instant::now());
                            step_log.push(format!("(user confirmed) {reason} -> ok"));
                        }
                        Err(e) => step_log.push(format!("{reason} -> FAILED: {e:#}")),
                    }
                } else {
                    log!("  cancelled ({})", answer.unwrap_or_else(|| "no answer".into()));
                    break;
                }
            }
            // Another app: launch it or bring it forward, then continue there.
            if let Some((open, name)) = switch.take() {
                let r = if open { self.backend.open_app(&name).map(|(_, w)| w) } else { self.backend.switch_to(&name) };
                match r {
                    Ok(w) => {
                        let title = w.get_name().unwrap_or_default();
                        log!("[end+{:>4} ms]   > {} {name} -> now in \"{title}\"", ms(Instant::now()), if open { "opened" } else { "switched to" });
                        emit(AgentEvent::Acting(format!("{} {name}", if open { "opened" } else { "switched to" })));
                        first_action.get_or_insert(Instant::now());
                        step_log.push(format!("{} {name} -> ok", if open { "open_app" } else { "switch_to" }));
                        step_log.push(format!("(now in the window \"{title}\")"));
                        window = w;
                        app_moved = true;
                        self.watch(&window, t0);
                        // Getting to the right app is progress (it's checked
                        // before the switch runs).
                        fast_progress = true;
                        vision_stalled = false;
                        // The new window may be a fresh screen for this brain.
                        self.fast.screen = None;
                        self.smart.screen = None;
                        if let Some(v) = &mut self.vision {
                            v.screen = None;
                        }
                    }
                    Err(e) => {
                        log!("[end+{:>4} ms]   x {name}: {e:#}", ms(Instant::now()));
                        let verb = if open { "open_app" } else { "switch_to" };
                        step_log.push(format!("{verb} {name} -> FAILED: {e:#}"));
                        if open && !std::mem::replace(&mut open_failed, true) {
                            step_log.push(open_failed_note(&name, &snap.snapshot));
                            fast_progress = true;
                            vision_stalled = false;
                        }
                    }
                }
            }
            // The model asked something: get the answer and keep going.
            // (Already shown and listened for since the ask line streamed in.)
            if let Some(q) = question.take() {
                log!("  (answer: {}; Esc or \"never mind\" to cancel)", self.answer_hint);
                let answer = if self.interactive {
                    let again = AgentEvent::Asking(q.clone());
                    match early_answer.take() {
                        Some(a) if is_cancel(&a) => Answer::Cancelled(format!("you said \"{}\"", a.trim())),
                        Some(a) => Answer::Said(a),
                        None => listen_answer(&mut voice, ANSWER_WINDOW, &again).await,
                    }
                } else {
                    blocked = Some(format!("question: {q}"));
                    Answer::Silence
                };
                match answer {
                    Answer::Cancelled(how) => {
                        log!("  question dismissed ({how}): stopping");
                        stopped = true;
                        break;
                    }
                    Answer::Said(a) => {
                        log!("[end+{:>4} ms]   you answered: {a}", ms(Instant::now()));
                        step_log.push(format!("You asked: \"{q}\". The user answered: \"{a}\" (part of the instruction now: keep to any limit it sets)"));
                        // Answering is talking to us: the speech was meant for
                        // Wingsuit whatever the first words were.
                        self.heard_unaddressed = false;
                        self.answers.push((q, a));
                        // Asking was this step's progress: the same brain goes
                        // on with the answer (it escalated every time before,
                        // costing the smart brain's ~1.5 s start).
                        vision_stalled = false;
                        fast_progress = true;
                    }
                    Answer::Silence => {
                        log!("  no answer: stopping");
                        break;
                    }
                }
            }
            // The vision brain says done, but its click changed nothing on
            // screen: don't take its word for it.
            if done && screen_unchanged && smart && !heavy {
                log!("[end+{:>4} ms]   the vision brain says done, but its last click changed nothing: the smart brain checks", ms(Instant::now()));
                done = false;
                heavy = true;
                let note = "(The last click changed nothing on screen, so the instruction is not done yet.)";
                step_log.push(note.into());
                history.push(note.into());
            }
            // Clicked, dragged or scrolled by pixels and said done in one reply,
            // before any screenshot could show it worked: look once more first
            // (either brain; also when the reply had tree actions too, which
            // the screen-diff above skips: "click Rectangle, drag, done" drew
            // nothing and was taken at its word).
            if done && smart && pixel_acted && !self.agent.dry_run {
                log!("[end+{:>4} ms]   the {} brain says done in the same reply as a pixel action: checking the screen first", ms(Instant::now()), if heavy { "smart" } else { "vision" });
                done = false;
                step_log.push("(You replied done in the same reply as a pixel action, before seeing its effect. Check this screenshot: if the instruction is complete reply done, otherwise fix it.)".into());
            }
            // A done that quotes on-screen text ("the title now reads \"X\"") is
            // checked like an expect; a claim that isn't there goes back once.
            // Not after pixel actions: there the tree doesn't show the content
            // (a chess move list, a canvas) and the quote is read off the
            // screenshot ("fxe6" was sent back, costing a step). Pixel dones
            // are still checked by the unchanged-screen and same-reply rules.
            if done && !done_checked && !pixels && !self.agent.dry_run {
                done_checked = true;
                let claims = summary.as_deref().map(quoted_claims).unwrap_or_default();
                // (What it typed is on screen by definition; field text checks are slow.)
                let lower = |s: &str| s.to_lowercase();
                let missing: Vec<String> = claims
                    .into_iter()
                    .filter(|c| !typed_all.iter().chain(typed.iter()).any(|t| lower(t).contains(&lower(c))))
                    .filter(|c| !win::on_screen(c, &self.backend, &window))
                    .collect();
                if let Some(c) = missing.first() {
                    log!("[end+{:>4} ms]   done says \"{c}\" is on screen, but it isn't: sending it back", ms(Instant::now()));
                    done = false;
                    step_log.push(format!(
                        "(Your done quotes \"{c}\", but no title, element or field on screen contains that text. If the instruction really is complete and that text is only visible as pixels, reply done again without quoting it; otherwise it isn't done yet: fix it.)"
                    ));
                }
            }
            // A limit the user set ("without using any hints", "don't save")
            // that the done itself says was broken ("Used another hint") goes
            // back once: it was replayed and claimed done twice on sudoku.com.
            if done && !limits_checked && !self.agent.dry_run {
                limits_checked = true;
                let asked = with_answers(text, &self.answers);
                let did: Vec<String> = summary.iter().cloned().chain(history.iter().cloned()).collect();
                if let Some((limit, word)) = broken_limit(&asked, &did) {
                    log!("[end+{:>4} ms]   done mentions \"{word}\", but the user said \"{limit}\": sending it back", ms(Instant::now()));
                    done = false;
                    step_log.push(format!(
                        "(The user said \"{limit}\", and what you did or reported mentions \"{word}\". If that broke the user's limit, undo it if you can and do the task within the limit, or reply done saying plainly what you couldn't do within it. If you kept to the limit, reply done again.)"
                    ));
                }
            }
            if done {
                finished = true;
                break;
            }
            if escalate && smart && !heavy {
                log!("[end+{:>4} ms]   vision brain escalated: the smart brain takes over", ms(Instant::now()));
                heavy = true;
            }
            if escalate && !smart {
                log!("[end+{:>4} ms]   fast brain escalated: the smart brain (with vision) takes over", ms(Instant::now()));
                smart = true;
            }
            // "set search display" + "expect Display" would find the typed text
            // itself: such an expectation can't confirm anything.
            let expectation = expectation.filter(|exp| {
                let e = exp.trim().to_lowercase();
                let own = typed.iter().any(|t| t.to_lowercase().contains(&e));
                if own {
                    log!("[end+{:>4} ms]   expect \"{exp}\" is just what was typed: not a check", ms(Instant::now()));
                }
                !own
            });
            if let (Some(exp), false) = (expectation, self.agent.dry_run) {
                let since = last_action.unwrap_or_else(Instant::now);
                if let Some(how) = win::verify(&exp, &snap.snapshot, self.watcher.as_ref(), &self.backend, &window, since) {
                    log!("[end+{:>4} ms]   verified \"{exp}\" {how}", ms(Instant::now()));
                    summary.get_or_insert(format!("done, \"{exp}\" appeared"));
                    finished = true;
                    break;
                }
                step_log.push(format!("expected \"{exp}\" but it did not appear"));
            }
            if self.agent.dry_run {
                break;
            }
            typed_all.extend(typed.iter().cloned());
            // (A confirmed click or a window switch may have run since the check above.)
            nothing_done = !step_log.iter().any(|l| l.ends_with("-> ok"));
            // Let the UI settle after pixel actions (animations, page loads).
            if smart && !nothing_done {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let target_window = crate::helpers::front_of_app(&self.backend, &window);
            snap = match self.backend.snapshot(&target_window) {
                Ok(s) => s,
                Err(_) => {
                    log!("[end+{:>4} ms]   the window closed: done", ms(Instant::now()));
                    finished = true;
                    break;
                }
            };
            if std::mem::take(&mut app_moved) {
                app = self.app_key(&target_window, &snap);
            }
        }
        if let Some(o) = &self.overlay {
            o.idle();
        }
        if stopped {
            log!("[end+{:>4} ms]   stopped by you (Esc or mouse)", ms(Instant::now()));
        }
        // Remember what worked when it took figuring out (several steps or
        // vision). Not when nothing was done for the user (ignored, failed), nor
        // after a question: the words alone don't say what was done (the
        // answer may have changed or limited it).
        let ignored_or_failed = summary.as_deref().is_some_and(|s| s.contains(wingsuit_core::action::IGNORED) || reports_failure(s));
        if self.agent.memory
            && finished
            && !self.agent.dry_run
            && (smart_steps > 0 || fast_steps + smart_steps >= 2)
            && !ignored_or_failed
            && self.answers.is_empty()
            && self.memory.record_recipe(&app, text, &history)
        {
            log!("[end+{:>4} ms]   remembered how to do this in {app}", ms(Instant::now()));
        }
        // Effort odds. Only what a lower rung showed counts: the fast brain
        // got the command and handed it over (or didn't); same for the vision
        // brain. A command that started higher says nothing about the lower
        // rung, so the odds can't feed on their own choice; skipping only
        // fades them. Only finished commands: a misheard name or a question
        // nobody answered says nothing about how hard the task was.
        if self.agent.memory && finished && !ignored_or_failed && !self.agent.dry_run {
            use crate::memory::Rung;
            if skipped_fast {
                self.memory.skipped(&app, text, Rung::Screenshots);
            } else if fast_steps > 0 {
                self.memory.observe(&app, text, Rung::Screenshots, smart);
            }
            if skipped_vision {
                self.memory.skipped(&app, text, Rung::Smart);
            } else if vision_steps > 0 {
                self.memory.observe(&app, text, Rung::Smart, heavy);
            }
        }
        let outcome = match (&summary, finished, stopped) {
            (Some(s), _, _) => s.clone(),
            (None, true, _) => "done".into(),
            (None, false, true) => "stopped by the user".into(),
            (None, false, false) => "not finished".into(),
        };
        if !outcome.contains(wingsuit_core::action::IGNORED) {
            let asked: String = self.answers.iter().map(|(_, a)| format!(" (answered: \"{a}\")")).collect();
            self.recent.push_back((self.commands, format!("\"{text}\"{asked} -> {}", win::short(&outcome, 200))));
        }
        if self.recent.len() > 4 {
            self.recent.pop_front();
        }
        log!(
            "--- first action {} ms, {}, {} fast + {} vision + {} smart steps | total so far: {}",
            first_action.map(ms).map(|v| v.to_string()).unwrap_or("-".into()),
            if finished { "finished" } else if stopped { "stopped" } else { "not finished" },
            fast_steps,
            vision_steps,
            heavy_steps,
            self.total
        );
        if let Some(p) = &self.total.plan {
            log!("    {p}");
        }
        emit(AgentEvent::Finished { finished, stopped });
        let path = if heavy_steps > 0 {
            "smart"
        } else if vision_steps > 0 {
            "vision"
        } else {
            "fast"
        };
        let mut r = report(path, first_action, finished, &outcome, self.total.since(&usage_before), history);
        r.fast_steps = fast_steps;
        r.vision_steps = vision_steps;
        r.smart_steps = heavy_steps;
        r.stopped = stopped;
        r.blocked = blocked;
        Ok(r)
    }

    fn handle_line(&self, line: &str, snap: &crate::platform::WindowSnapshot, frame: Option<&Frame>, t0: Instant, st: &mut StepState<'_>) {
        let ms = |t: Instant| t.saturating_duration_since(t0).as_millis();
        // After a pause point (confirmation or question) the rest of the reply waits.
        if *st.halted || crate::platform::stop::requested() {
            return;
        }
        // "plan: open the menu; pick Relocate; choose Shipped": the smart brain's
        // outline for a long instruction. Not an action.
        if let Some(plan) = line.strip_prefix("plan:").or_else(|| line.strip_prefix("Plan:")) {
            log!("[end+{:>4} ms]   plan: {}", ms(Instant::now()), plan.trim());
            return;
        }
        let Some(parsed) = parse_line(line) else { return };
        let action = match parsed {
            Ok(a) => a,
            Err(ParseError::Prose) => {
                st.ignored.push(line.to_string());
                log!("[end+{:>4} ms]   ~ ignored: {}", ms(Instant::now()), win::short(line, 90));
                return;
            }
            Err(e) => {
                log!("[end+{:>4} ms]   x {} (invalid: {e})", ms(Instant::now()), win::short(line, 90));
                st.step_log.push(format!("{line} -> invalid ({e})"));
                return;
            }
        };
        let at = Instant::now();
        if let Action::Zoom(x, y) = action {
            log!("[end+{:>4} ms]   > zoom {x:.0} {y:.0} (close-up next step)", ms(at));
            self.zoom_at.set(Some((x, y)));
            *st.want_look = true;
            st.step_log.push(format!("{line} -> close-up attached next"));
            return;
        }
        let id = match action.target() {
            Some(t) => match snap.snapshot.resolve(t) {
                Ok(r) => Some(r.id),
                Err(e) => {
                    log!("[end+{:>4} ms]   x {line} ({e})", ms(at));
                    st.step_log.push(format!("{line} -> FAILED: {e}"));
                    return;
                }
            },
            None => None,
        };
        let shown = id
            .and_then(|i| snap.snapshot.find(i))
            .map(|n| format!("{line} -> {}", label(n)))
            .or_else(|| pixel_hit(&action, frame, &snap.snapshot).map(|n| format!("{line} (on {})", label(n))))
            .unwrap_or_else(|| line.to_string());
        // A disabled control does nothing: say so instead of "ok" (Haiku once
        // "cleared" the calculator with the disabled "Clear all memory").
        if matches!(action, Action::Click(_) | Action::DoubleClick(_) | Action::RightClick(_) | Action::Type { .. } | Action::Set { .. })
            && id.and_then(|i| snap.snapshot.find(i)).is_some_and(|n| !n.enabled)
        {
            log!("[end+{:>4} ms]   x {shown} (disabled)", ms(at));
            st.step_log.push(format!("{shown} -> FAILED: the element is disabled"));
            return;
        }
        // Never quit Wingsuit itself: refused outright (no confirmation, --yes
        // doesn't skip it), and the rest of the reply waits.
        if win::ends_wingsuit(&self.backend, snap, &action, id, frame) {
            log!("[end+{:>4} ms]   x {shown} (refused: it would quit Wingsuit itself)", ms(at));
            self.say_cant_quit();
            st.step_log.push(format!("{shown} -> {}", win::REFUSED_SELF));
            *st.halted = true;
            return;
        }
        if !self.agent.yes
            && !self.agent.dry_run
            && let Some(reason) = wingsuit_core::safety::needs_confirmation(&action, id.and_then(|i| snap.snapshot.find(i)))
        {
            if let Some(n) = id.and_then(|i| snap.snapshot.find(i)) {
                self.look(n.rect);
            }
            log!("\n  ⚠  about to {reason}. Say or type \"yes\" to continue, anything else to cancel.");
            emit(AgentEvent::Confirm(reason.clone()));
            if self.interactive {
                EXPECT_REPLY.store(true, std::sync::atomic::Ordering::SeqCst);
                crate::platform::stop::set_answering(true);
            }
            *st.pending_confirm = Some((action, id, reason));
            *st.halted = true;
            return;
        }
        // Move the agent cursor to what's being acted on (and remember it).
        if let Some(n) = id.and_then(|i| snap.snapshot.find(i)) {
            self.look(n.rect);
            if !n.rect.is_empty() {
                self.last_point.set(Some(n.rect.center()));
            }
        } else if let (Some(f), Some((x, y))) = (frame, pixel_of(&action)) {
            let p = f.to_screen(x, y);
            self.look_point(p);
            self.last_point.set(Some(p));
        }
        let result = if self.agent.dry_run {
            // Nothing reaches the app: expand and zoom do nothing here.
            Ok(match &action {
                Action::Read(_) => Outcome::Read(id),
                Action::Expand(_) | Action::Zoom(..) => Outcome::Ok,
                _ => Outcome::of_meta(&action, id).and_then(Result::ok).unwrap_or(Outcome::Ok),
            })
        } else {
            self.backend.execute_with(snap, &action, id, frame)
        };
        match result {
            Ok(Outcome::Ok) => {
                st.first_action.get_or_insert(at);
                *st.last_action = Some(Instant::now());
                log!("[end+{:>4} ms]   > {shown}", ms(at));
                emit(AgentEvent::Acting(shown.clone()));
                st.step_log.push(format!("{shown} -> ok"));
                if let Action::Type { text, .. } | Action::Set { text, .. } | Action::TypeText(text) = &action {
                    st.typed.push(text.clone());
                }
                if let Some(p) = pixel_of(&action) {
                    *st.pixels = true;
                    // The agent cursor is drawn at this point (a drag's start):
                    // where a drag ends must still count as a change.
                    st.points.push(p);
                }
            }
            Ok(Outcome::Expect(t)) => *st.expectation = Some(t),
            Ok(Outcome::Read(Some(i))) => {
                log!("[end+{:>4} ms]   > read #{i} (its whole text next step)", ms(at));
                st.read.insert(i);
                st.step_log.push(format!("{shown} {SHOWN_NEXT}"));
            }
            Ok(Outcome::Read(None)) => {
                log!("[end+{:>4} ms]   > read (every field's text next step)", ms(at));
                *st.read_all = true;
                st.step_log.push(format!("{line} {SHOWN_NEXT}"));
            }
            Ok(Outcome::Expand(i)) => {
                st.step_log.push(format!("{shown} {SHOWN_NEXT}"));
                st.expanded.insert(i);
            }
            Ok(Outcome::Look) => {
                log!("[end+{:>4} ms]   > look (fresh screenshot next step)", ms(at));
                *st.want_look = true;
            }
            Ok(Outcome::Escalate) => *st.escalate = true,
            Ok(Outcome::Ask(q)) => {
                // Show the question and listen for the answer now, not when the
                // whole reply has streamed in.
                log!("\n[end+{:>4} ms] wingsuit asks: {q}", ms(at));
                emit(AgentEvent::Asking(q.clone()));
                if self.interactive {
                    EXPECT_REPLY.store(true, std::sync::atomic::Ordering::SeqCst);
                    crate::platform::stop::set_answering(true);
                }
                *st.question = Some(q);
                *st.halted = true;
            }
            Ok(Outcome::OpenApp(n)) => {
                *st.switch = Some((true, n));
                *st.halted = true;
            }
            Ok(Outcome::SwitchTo(q)) => {
                *st.switch = Some((false, q));
                *st.halted = true;
            }
            Ok(Outcome::Learn(t)) => st.learned.push(t),
            Ok(Outcome::Say(t)) => {
                log!("wingsuit: {t}");
                emit(AgentEvent::Say(t));
            }
            // Said to Wingsuit (wake phrase, push-to-talk, an answer): never
            // "not meant for me", whatever an earlier note in the session said.
            Ok(Outcome::Done(t)) if t == wingsuit_core::action::IGNORED && !self.heard_unaddressed => {
                log!("[end+{:>4} ms]   x ignore (refused: the user said this to Wingsuit)", ms(at));
                st.step_log.push(format!("ignore -> FAILED: {IGNORE_REFUSED}"));
            }
            Ok(Outcome::Done(t)) => {
                *st.done = true;
                *st.summary = Some(format!("done: {t}"));
                log!("[end+{:>4} ms]   done {t}", ms(at));
            }
            Err(e) => {
                log!("[end+{:>4} ms]   x {shown} ({e:#})", ms(at));
                st.step_log.push(format!("{shown} -> FAILED: {e:#}"));
            }
        }
    }
}

struct StepState<'s> {
    step_log: &'s mut Vec<String>,
    expectation: &'s mut Option<String>,
    last_action: &'s mut Option<Instant>,
    first_action: &'s mut Option<Instant>,
    done: &'s mut bool,
    escalate: &'s mut bool,
    want_look: &'s mut bool,
    expanded: &'s mut HashSet<usize>,
    read: &'s mut HashSet<usize>,
    read_all: &'s mut bool,
    pending_confirm: &'s mut Option<(Action, Option<usize>, String)>,
    question: &'s mut Option<String>,
    halted: &'s mut bool,
    switch: &'s mut Option<(bool, String)>,
    learned: &'s mut Vec<String>,
    /// A pixel action (click_at, drag…) ran: the tree didn't show the target.
    pixels: &'s mut bool,
    /// Lines that were neither actions nor errors (prose, stray markup).
    ignored: &'s mut Vec<String>,
    /// Screenshot points pixel actions hit this step (the agent cursor goes there).
    points: &'s mut Vec<(f32, f32)>,
    /// Text typed or set this step: an `expect` that only finds it proves nothing.
    typed: &'s mut Vec<String>,
    /// How the command ended, for the recap of recent commands.
    summary: &'s mut Option<String>,
}

/// How waiting for the user's answer ended.
#[derive(Debug, PartialEq)]
enum Answer {
    Said(String),
    /// Dismissed: Esc, the menu's Stop, or "never mind" (what happened).
    Cancelled(String),
    /// Nothing within the time limit, or the voice input ended.
    Silence,
}

/// Wait for the user's answer: the next spoken utterance in live mode, or a
/// typed line otherwise. Esc (or the menu's "Stop current task") and a
/// cancel phrase ("never mind") end it at once; moving the mouse doesn't.
/// While waiting, the answer's live transcript and then the final one go to
/// the caption like a command's; noise that transcribes to nothing puts
/// `question` back on screen.
async fn listen_answer(voice: &mut Option<(&mut mpsc::UnboundedReceiver<Voice>, &mut VecDeque<Voice>)>, timeout: Duration, question: &AgentEvent) -> Answer {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            EXPECT_REPLY.store(false, std::sync::atomic::Ordering::SeqCst);
            crate::platform::stop::set_answering(false);
        }
    }
    EXPECT_REPLY.store(true, std::sync::atomic::Ordering::SeqCst);
    crate::platform::stop::set_answering(true);
    let _reset = Reset;
    let deadline = tokio::time::Instant::now() + timeout;
    let stopped = || crate::platform::stop::requested().then(|| Answer::Cancelled("stopped (Esc or the menu)".into()));
    let said = |text: String| {
        if is_cancel(&text) {
            Answer::Cancelled(format!("you said \"{}\"", text.trim()))
        } else {
            emit(AgentEvent::Answered(text.clone()));
            Answer::Said(text)
        }
    };
    match voice {
        Some((rx, _)) => loop {
            if let Some(a) = stopped() {
                return a;
            }
            let tick = tokio::time::sleep(Duration::from_millis(50));
            tokio::select! {
                v = tokio::time::timeout_at(deadline, rx.recv()) => match v {
                    Ok(Some(Voice::Final { text, .. })) if !text.trim().is_empty() => return said(text),
                    Ok(Some(Voice::Final { .. })) => emit(question.clone()),
                    Ok(Some(Voice::Partial(t, _))) => emit(AgentEvent::Partial(t)),
                    Ok(Some(Voice::End)) | Ok(None) | Err(_) => return Answer::Silence,
                    Ok(Some(Voice::SpeechStart)) => continue,
                },
                _ = tick => {}
            }
        },
        None => {
            let mut read = tokio::task::spawn_blocking(|| {
                let mut s = String::new();
                std::io::stdin().read_line(&mut s).ok().map(|_| s.trim().to_string())
            });
            loop {
                if let Some(a) = stopped() {
                    return a;
                }
                let tick = tokio::time::sleep(Duration::from_millis(50));
                tokio::select! {
                    r = tokio::time::timeout_at(deadline, &mut read) => return match r {
                        Ok(Ok(Some(s))) if !s.is_empty() => said(s),
                        _ => Answer::Silence,
                    },
                    _ = tick => {}
                }
            }
        }
    }
}

/// The window's biggest content area has nothing the tree can describe: a
/// childless Document/Pane/Custom covering at least a third of the window.
fn blank_main_area(s: &Snapshot) -> bool {
    // An app with plenty of named controls (Calculator: ~40 buttons) is not
    // custom-drawn even if some pane is empty.
    fn named_controls(n: &wingsuit_core::UiNode) -> usize {
        usize::from((n.actionable || n.editable) && !n.name.trim().is_empty()) + n.children.iter().map(named_controls).sum::<usize>()
    }
    if named_controls(&s.root) >= 12 {
        return false;
    }
    let area = |r: &Rect| ((r.right - r.left).max(0) as i64) * ((r.bottom - r.top).max(0) as i64);
    let total = area(&s.root.rect).max(1);
    fn walk(n: &wingsuit_core::UiNode, total: i64, area: &dyn Fn(&Rect) -> i64) -> bool {
        let blank = matches!(n.role.as_str(), "Document" | "Pane" | "Custom" | "Image")
            && n.children.is_empty()
            && area(&n.rect) * 3 >= total;
        blank || n.children.iter().any(|c| walk(c, total, area))
    }
    walk(&s.root, total, &area)
}

fn short_action(a: &Action) -> String {
    match a {
        Action::Click(t) | Action::DoubleClick(t) | Action::RightClick(t) | Action::Focus(t) => format!("click {t}"),
        Action::Type { target, text } | Action::Set { target, text } => format!("type \"{text}\" into {target}"),
        Action::Key(k) => format!("key {}", k.join("+")),
        other => format!("{other:?}"),
    }
}

/// `WINGSUIT_DEBUG_REPLIES=1`: log every raw reply line from the model.
fn debug_replies() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WINGSUIT_DEBUG_REPLIES").is_some())
}

/// The named control a pixel click lands on, when the tree shows it: the
/// step history then says what was clicked ("click_at 522 273 (on MenuItem
/// \"Save to Watch later\")"), so a brain taking over knows what's done
/// instead of redoing it. Big containers (a page, a pane) say nothing.
fn pixel_hit<'s>(a: &Action, frame: Option<&wingsuit_core::vision::Frame>, snap: &'s Snapshot) -> Option<&'s wingsuit_core::UiNode> {
    let (x, y) = match *a {
        Action::ClickAt(x, y) | Action::DoubleClickAt(x, y) | Action::RightClickAt(x, y) => (x, y),
        _ => return None,
    };
    let n = snap.node_at(frame?.to_screen(x, y))?;
    (!n.name.trim().is_empty() && !is_container(&n.role)).then_some(n)
}

/// Roles that cover a whole area rather than one control.
fn is_container(role: &str) -> bool {
    matches!(role, "Window" | "Pane" | "Group" | "Document" | "WebArea" | "ScrollArea" | "Application" | "Custom" | "Tab" | "TabList" | "List" | "Table" | "Tree" | "Toolbar" | "MenuBar")
}

fn pixel_of(a: &Action) -> Option<(f32, f32)> {
    match *a {
        Action::ClickAt(x, y) | Action::DoubleClickAt(x, y) | Action::RightClickAt(x, y) | Action::Hover(x, y) | Action::Scroll(x, y, _) => Some((x, y)),
        Action::Drag(x, y, _, _) => Some((x, y)),
        _ => None,
    }
}

/// `wingsuit ask`: one typed instruction through the same engine.
pub async fn ask(text: &str, target: &Target, agent: &AgentArgs) -> Result<()> {
    let mut engine = Engine::start(agent, target).await?;
    let t0 = Instant::now();
    engine.command(text, t0, None).await?;
    if let Some(o) = engine.overlay.take() {
        o.idle();
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// `wingsuit live`: continuous voice control.
pub async fn live(files: Vec<PathBuf>, activation: &Activation, target: &Target, agent: &AgentArgs) -> Result<()> {
    live_until(files, activation, target, agent, std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))).await
}

/// Like [`live`], until `stop` is set (the app pauses or restarts it).
pub async fn live_until(
    files: Vec<PathBuf>,
    activation: &Activation,
    target: &Target,
    agent: &AgentArgs,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<()> {
    let stop_worker = stop.clone();
    let prime = activation.prime;
    let ptt_keys = activation.ptt_keys.clone();
    let mut engine = Engine::start(agent, target).await?;
    let keys = crate::keys::shortcut_label(&ptt_keys);
    engine.answer_hint = if !files.is_empty() {
        "the next recording".into()
    } else if activation.wake_word {
        format!("just say it, no wake phrase needed; or hold {keys}")
    } else {
        format!("hold {keys} and say it")
    };

    // Voice worker.
    let (voice_tx, mut voice_rx) = mpsc::unbounded_channel::<Voice>();
    let (next_tx, next_rx) = std::sync::mpsc::channel::<()>();
    let wake_word = activation.wake_word && files.is_empty();
    // With the wake word the mic is always analysed (voice activity
    // detection); otherwise only while push-to-talk is held.
    // Wake mode: partials every 250 ms so "Hey Wingsuit" is caught quickly, and
    // 500 ms of silence ends a sentence.
    let languages = agent.speech_languages();
    let language = languages.as_deref();
    let mut pipeline =
        // (Recordings go through voice activity detection too, like the mic
        // with the wake word: same partials and endpointing to test.)
        if wake_word || !files.is_empty() { voice::pipeline(Mode::Vad, 250, 500, language)? } else { voice::pipeline(Mode::PushToTalk, 400, 300, language)? };
    // Names the recognizer should expect (macOS): set now, then kept up to
    // date off the voice path, every 10 s and after each command; the voice
    // worker hands a new list to the recognizer between chunks (it applies
    // from the next utterance).
    let vocab_slot: std::sync::Arc<std::sync::Mutex<Option<Vec<String>>>> = Default::default();
    let (vocab_poke, vocab_rx) = std::sync::mpsc::channel::<()>();
    if pipeline.wants_vocabulary() {
        let first = crate::helpers::vocabulary(Some(&engine.backend));
        pipeline.set_vocabulary(&first);
        let (slot, stop_vocab) = (vocab_slot.clone(), stop_worker.clone());
        std::thread::Builder::new().name("wingsuit-vocab".into()).spawn(move || {
            let backend = crate::platform::Backend::new().ok();
            let mut last = first;
            loop {
                match vocab_rx.recv_timeout(Duration::from_secs(10)) {
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    _ if stop_vocab.load(std::sync::atomic::Ordering::SeqCst) => return,
                    _ => {}
                }
                let v = crate::helpers::vocabulary(backend.as_ref());
                if v != last {
                    *slot.lock().unwrap() = Some(v.clone());
                    last = v;
                }
            }
        })?;
    }
    let vocab_worker = vocab_slot.clone();
    std::thread::Builder::new().name("wingsuit-voice".into()).spawn(move || {
        let vocab_slot = vocab_worker;
        let send = |v: Voice| {
            let _ = voice_tx.send(v);
        };
        let forward = |e: VoiceEvent, send: &dyn Fn(Voice)| match e {
            VoiceEvent::SpeechStart { .. } => send(Voice::SpeechStart),
            VoiceEvent::Partial { text, pausing, .. } => send(Voice::Partial(text, pausing)),
            VoiceEvent::Final { .. } => {}
        };
        if !files.is_empty() {
            for path in files {
                if next_rx.recv().is_err() {
                    return;
                }
                let Ok((samples, end)) = voice::load_wav(&path) else { continue };
                let mut fin = String::new();
                let speech_end = voice::play_file(&mut pipeline, &samples, end, true, &mut |e| {
                    if let VoiceEvent::Final { text, .. } = &e {
                        fin = text.clone();
                    }
                    forward(e, &send);
                });
                send(Voice::Final { text: fin, speech_end, addressed: true });
            }
            let _ = next_rx.recv();
            send(Voice::End);
            return;
        }
        let Ok(mic) = wingsuit_voice::mic::start() else {
            log!("no microphone");
            send(Voice::End);
            return;
        };
        if wake_word {
            log!("mic: {}. Say \"Wingsuit…\" (or \"Hey Wingsuit…\") or hold the push-to-talk keys. Ctrl+C to quit.", mic.device);
        } else {
            log!("mic: {}. Hold the push-to-talk keys and talk; release to send. Ctrl+C to quit.", mic.device);
        }
        let mut ptt_held = false;
        // Wake word state: heard in the current utterance, or "Hey Wingsuit"
        // said alone and we're waiting for the command.
        let mut woke_now = false;
        // The utterance after a bare "Hey Wingsuit" is addressed to us.
        let mut after_bare_wake = false;
        // A sentence that sounded unfinished, waiting for the rest:
        // (text so far, when it ended, addressed, send it at).
        let mut held: Option<(String, Instant, bool, Instant)> = None;
        // Speech is under way (between the VAD's start and its final).
        let mut speaking = false;
        let mut awaiting_until: Option<Instant> = None;
        // Speech nobody addressed gets only its start decoded, unless the
        // wake phrase is there (see set_partial_window below).
        let wake_said: fn(&str) -> bool = |t| crate::wake::strip_wake(t).is_some();
        pipeline.set_wake_check(Some(wake_said));
        loop {
            if stop_worker.load(std::sync::atomic::Ordering::SeqCst) {
                send(Voice::End);
                return;
            }
            if let Some(v) = vocab_slot.lock().unwrap().take() {
                pipeline.set_vocabulary(&v);
            }
            let Ok(mut chunk) = mic.rx.recv_timeout(Duration::from_millis(30)) else { continue };
            // Never work on stale audio: if transcription fell behind the
            // microphone (it once lagged by minutes on a video talking non-stop),
            // skip what's waiting and start fresh. Otherwise old speech would be
            // heard as new, and as push-to-talk if the key is down now.
            let mut waiting = Vec::new();
            while let Ok(more) = mic.rx.try_recv() {
                waiting.push(more);
            }
            let behind: usize = waiting.iter().map(Vec::len).sum();
            if behind > 2 * wingsuit_voice::SAMPLE_RATE as usize {
                log!("[voice] fell {:.1} s behind the microphone: skipped it", behind as f32 / wingsuit_voice::SAMPLE_RATE as f32);
                pipeline.reset();
                woke_now = false;
                continue;
            }
            for more in waiting {
                chunk.extend(more);
            }
            let ptt = crate::platform::keys_down(&ptt_keys);
            // The rest of an unfinished sentence didn't come (or push-to-talk
            // took over): send what we have.
            if let Some((_, _, _, at)) = &held
                && ((Instant::now() >= *at && !speaking) || ptt)
            {
                let (text, speech_end, addressed, _) = held.take().unwrap();
                send(Voice::Final { text, speech_end, addressed });
            }
            if ptt || ptt_held {
                if ptt {
                    if !ptt_held {
                        ptt_held = true;
                        woke_now = false;
                        if wake_word {
                            // Start a fresh utterance for the push-to-talk turn.
                            send(Voice::SpeechStart);
                        }
                    }
                    pipeline.set_partial_window(None);
                    for e in pipeline.push(&chunk) {
                        match e {
                            VoiceEvent::SpeechStart { .. } if !wake_word => send(Voice::SpeechStart),
                            VoiceEvent::Partial { text, pausing, .. } => send(Voice::Partial(text, pausing)),
                            VoiceEvent::Final { text, speech_end, .. } if wake_word && !text.trim().is_empty() => {
                                send(Voice::Final { text, speech_end, addressed: true })
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                // Released: whatever was said is the command.
                ptt_held = false;
                let speech_end = Instant::now();
                let text = match pipeline.end_turn() {
                    Some(VoiceEvent::Final { text, .. }) => text,
                    _ => String::new(),
                };
                // (Nothing recognised: nothing to do.)
                if !text.trim().is_empty() {
                    send(Voice::Final { text, speech_end, addressed: true });
                }
                continue;
            }
            if !wake_word {
                continue;
            }
            // Follow-up window / command running: no wake phrase needed.
            if conversation_open() && awaiting_until.is_none() {
                awaiting_until = Some(Instant::now() + Duration::from_secs(2));
            }
            if EXPECT_REPLY.load(std::sync::atomic::Ordering::SeqCst) && awaiting_until.is_none() {
                // The agent asked something: the next utterance is the answer.
                awaiting_until = Some(Instant::now() + Duration::from_secs(60));
            }
            if awaiting_until.is_some_and(|t| Instant::now() > t) && !conversation_open() {
                awaiting_until = None;
                emit(AgentEvent::FollowUpEnded);
            }
            // Only listening for the wake phrase: partials (and the final
            // transcript, unless it has the phrase) need just the start. The
            // rest of a held sentence is ours however long it takes.
            pipeline.set_partial_window(if woke_now || awaiting_until.is_some() || held.is_some() { None } else { Some(Duration::from_secs(4)) });
            for e in pipeline.push(&chunk) {
                match e {
                    VoiceEvent::SpeechStart { .. } => {
                        speaking = true;
                        if awaiting_until.is_some() {
                            // Still talking to us: keep the conversation open.
                            open_follow_up();
                            send(Voice::SpeechStart);
                        }
                    }
                    VoiceEvent::Partial { text, pausing, .. } => {
                        if !woke_now && awaiting_until.is_none() && crate::wake::strip_wake(&text).is_some() {
                            woke_now = true;
                            emit(AgentEvent::Woke);
                            send(Voice::SpeechStart);
                        }
                        if woke_now || awaiting_until.is_some() || held.is_some() {
                            let rest = crate::wake::strip_wake(&text).unwrap_or(text);
                            if !rest.is_empty() {
                                // The caption shows the whole sentence, held part included.
                                let shown = match &held {
                                    Some((so_far, ..)) => format!("{so_far} {rest}"),
                                    None => rest,
                                };
                                send(Voice::Partial(shown, pausing));
                            }
                        }
                    }
                    VoiceEvent::Final { text, speech_end, decode, .. } => {
                        speaking = false;
                        let stripped = crate::wake::strip_wake(&text);
                        if stripped.is_some() && !woke_now && awaiting_until.is_none() {
                            emit(AgentEvent::Woke);
                            send(Voice::SpeechStart);
                        }
                        if stripped.is_some() {
                            log!("[wake] on \"{text}\"");
                        }
                        // A noisy partial ("a wing sit…") woke it, but the final
                        // transcript has no wake phrase: not for us.
                        if woke_now && stripped.is_none() && awaiting_until.is_none() && held.is_none() {
                            log!("[wake] a partial matched, the final didn't: dropped \"{text}\"");
                            emit(AgentEvent::FollowUpEnded);
                        } else if text.trim().is_empty() {
                            // Noise that transcribed to nothing: not a bare "Hey
                            // Wingsuit" (that made the next sentence count as
                            // addressed and kept the follow-up window open).
                        } else if stripped.is_some() || awaiting_until.is_some() || held.is_some() {
                            let woke = stripped.is_some();
                            let mut addressed = woke || after_bare_wake || EXPECT_REPLY.load(std::sync::atomic::Ordering::SeqCst);
                            let mut command = stripped.unwrap_or(text);
                            if woke && command.trim().is_empty() && held.is_none() {
                                // "Hey Wingsuit" alone: listen for the command next.
                                awaiting_until = Some(Instant::now() + Duration::from_secs(8));
                                after_bare_wake = true;
                                open_follow_up();
                            } else {
                                // The rest of a held sentence: one instruction.
                                let mut first_end = speech_end;
                                if let Some((so_far, end0, addr0, _)) = held.take() {
                                    command = format!("{so_far} {}", command.trim());
                                    addressed |= addr0;
                                    first_end = end0;
                                }
                                after_bare_wake = false;
                                match unfinished(&command) {
                                    Some(wait) => {
                                        // Sounds cut off: wait for the rest (and accept
                                        // it without the wake phrase).
                                        held = Some((command, first_end, addressed, Instant::now() + wait));
                                        awaiting_until = Some(Instant::now() + wait + Duration::from_secs(2));
                                    }
                                    None => {
                                        awaiting_until = None;
                                        log!("[voice] final transcript: {} ms decode, {} ms after speech ended", decode.as_millis(), speech_end.elapsed().as_millis());
                                        send(Voice::Final { text: command, speech_end, addressed });
                                    }
                                }
                            }
                        }
                        // Anything else is not for us and is dropped.
                        woke_now = false;
                    }
                }
            }
        }
    })?;
    let _ = next_tx.send(());

    let mut stash: VecDeque<Voice> = VecDeque::new();
    let mut prime_due = false;
    let mut prime_pending: Option<oneshot::Receiver<Result<TurnResult>>> = None;
    let mut speech_snap: Option<Snapshot> = None;
    // Speculative first steps started during the current utterance (only on
    // a complete-sounding partial taken as the speaker paused: "Write the
    // word." mid-sentence is a premature full stop).
    let mut planned_this_utterance = 0usize;

    loop {
        let v = match stash.pop_front() {
            Some(v) => v,
            None => tokio::select! {
                v = voice_rx.recv() => match v {
                    Some(v) => v,
                    None => break,
                },
                // Quiet for a while: the backup session may idle off.
                _ = tokio::time::sleep(Duration::from_secs(30)) => {
                    engine.backup_idle();
                    continue;
                }
            },
        };
        match v {
            Voice::End => break,
            Voice::SpeechStart => {
                emit(AgentEvent::Listening);
                engine.backup_wake().await;
                // Read the screen now (cheap) for previews and priming.
                speech_snap = win::pick_window(&engine.backend, target).ok().and_then(|w| engine.backend.snapshot(&w).ok()).map(|s| {
                    if let Some(r) = win::focused_rect(&s.snapshot.root) {
                        engine.look(r);
                    }
                    s.snapshot
                });
                prime_due = prime;
                prime_pending = None;
                planned_this_utterance = 0;
            }
            Voice::Partial(text, pausing) => {
                emit(AgentEvent::Partial(text.clone()));
                let Some(snap) = &speech_snap else { continue };
                let plan = if agent.no_reflex { None } else { wingsuit_core::reflex::plan(&text, snap) };
                if let Some(p) = &plan
                    && let Some(t) = p.actions.first().and_then(|a| a.target())
                    && let Ok(r) = snap.resolve(t)
                    && let Some(n) = snap.find(r.id)
                {
                    engine.look(n.rect);
                }
                // It sounds like a complete instruction: start the first step now
                // (buffered until the final transcript confirms these words).
                if plan.is_none()
                    // Opt-in: the final transcript comes ~0.3-0.5 s after speech
                    // ends, about when a pause is detected, so it gained ~nothing
                    // and fired too early on commas (measured Dec 17).
                    && std::env::var_os("WINGSUIT_PLAN_AHEAD").is_some()
                    && !BUSY.load(std::sync::atomic::Ordering::SeqCst)
                    && planned_this_utterance < 3
                    && !text.starts_with('…')
                    && text.split_whitespace().count() >= 2
                    && unfinished(&text).is_none()
                    && pausing
                    && engine.spec.as_ref().is_none_or(|s| !same_words(&s.text, &text))
                {
                    if let Some(rx) = prime_pending.take()
                        && let Ok(Ok(r)) = rx.await
                    {
                        engine.total.add(&r.usage);
                        engine.fast.record(&r.usage);
                    }
                    prime_due = false;
                    planned_this_utterance += 1;
                    engine.speculate(&text).await;
                }
                // Prime the fast brain with the screen while the user talks.
                if prime_due && plan.is_none() {
                    prime_due = false;
                    engine.fast.maybe_rotate(false).await;
                    if let Some(screen) = engine.fast.screen_message(snap, &RenderOptions::default()) {
                        let (_rx, done) = engine.fast.send(format!("CONTEXT ONLY (the user is still speaking, don't act).\n{screen}"), None);
                        prime_pending = Some(done);
                    }
                }
            }
            Voice::Final { text, speech_end, addressed } => {
                if !addressed && text.split_whitespace().count() > UNADDRESSED_MAX_WORDS {
                    log!("\n[end+{:>4} ms] ignored (long, no wake phrase: background audio?): \"{}\"", speech_end.elapsed().as_millis(), win::short(&text, 120));
                    engine.drop_speculation().await;
                    close_follow_up();
                    let _ = next_tx.send(());
                    continue;
                }
                log!("\n[end+{:>4} ms] heard{}: \"{text}\"", speech_end.elapsed().as_millis(), if addressed { "" } else { " (no wake phrase)" });
                engine.heard_unaddressed = !addressed;
                emit(AgentEvent::Heard(text.clone()));
                if let Some(rx) = prime_pending.take()
                    && let Ok(Ok(r)) = rx.await
                {
                    engine.total.add(&r.usage);
                    engine.fast.record(&r.usage);
                }
                if text.trim().is_empty() {
                    engine.drop_speculation().await;
                }
                if !text.trim().is_empty()
                    && let Err(e) = engine.command(&text, speech_end, Some((&mut voice_rx, &mut stash))).await
                {
                    log!("(command failed: {e:#})");
                }
                engine.heard_unaddressed = false;
                let _ = next_tx.send(());
                // Windows may have changed (a site opened): new names to expect.
                let _ = vocab_poke.send(());
            }
        }
    }
    if let Some(o) = engine.overlay.take() {
        o.idle();
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Answer, HOLD_COMMAND, HOLD_CONNECTOR, HOLD_UNPUNCTUATED, Voice, bare_command, broken_limit, XmlLines, answers_note, is_cancel, is_drawing, is_stop, lifted_cap, listen_answer, needs_reasoning, smart_escalated, ESCALATED_SMART_THINKING_CAP, SMART_THINKING_CAP, open_failed_note, quoted_claims, reflex_before_launch,
        recap, reports_failure, same_words, unaddressed_note, unfinished, with_answers,
    };
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};
    use wingsuit_core::{Snapshot, UiNode};

    #[test]
    fn ignore_is_offered_only_for_speech_heard_without_the_wake_phrase() {
        // Not in the system prompts (a session keeps them for every
        // instruction, addressed or not)...
        for p in [crate::prompt::SYSTEM, crate::prompt::SMART, crate::prompt::VISION_FIRST] {
            assert!(!p.contains("ignore"));
        }
        // ...only in the note that comes with such speech.
        assert!(unaddressed_note(None).contains("Reply only ignore if"));
        assert!(super::IGNORE_REFUSED.contains("meant for you"));
    }

    #[test]
    fn cancel_phrases_dismiss_a_question_answers_dont() {
        for c in ["never mind", "Never mind.", "cancel", "Stop!", "forget it", "no, forget about it", "lascia stare", "Annulla", "niente", "basta", "lascia perdere", "nothing, thanks", "ok never mind"] {
            assert!(is_cancel(c), "{c}");
        }
        for a in ["no", "yes", "cancel the meeting", "the second one", "stop the music", "use another hint", "nothing on this page works", ""] {
            assert!(!is_cancel(a), "{a}");
        }
    }

    #[tokio::test]
    async fn waiting_for_an_answer_ends_on_a_cancel_phrase_or_esc() {
        let q = crate::events::AgentEvent::Asking("Which app?".into());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut stash = VecDeque::new();
        let final_of = |t: &str| Voice::Final { text: t.into(), speech_end: Instant::now(), addressed: true };
        // An answer.
        tx.send(final_of("open Rendimento")).unwrap();
        let mut voice = Some((&mut rx, &mut stash));
        assert_eq!(listen_answer(&mut voice, Duration::from_secs(5), &q).await, Answer::Said("open Rendimento".into()));
        assert!(!crate::platform::stop::answering());
        // "never mind" dismisses it.
        tx.send(final_of("Never mind.")).unwrap();
        assert!(matches!(listen_answer(&mut voice, Duration::from_secs(5), &q).await, Answer::Cancelled(_)));
        // Esc (or the menu's Stop) while nobody talks: at once, not after the time limit.
        let started = Instant::now();
        let esc = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            crate::platform::stop::request();
        });
        assert!(matches!(listen_answer(&mut voice, Duration::from_secs(30), &q).await, Answer::Cancelled(_)));
        assert!(started.elapsed() < Duration::from_secs(2));
        esc.await.unwrap();
        crate::platform::stop::reset();
        // Silence: no answer when the time is up.
        assert_eq!(listen_answer(&mut voice, Duration::from_millis(100), &q).await, Answer::Silence);
    }

    #[test]
    fn answers_become_part_of_the_instruction() {
        let a = vec![("Use another hint, or something else?".to_string(), "Solve the first number without using any hints".to_string())];
        let n = answers_note(&a);
        assert!(n.contains("The user answered: \"Solve the first number without using any hints\""));
        assert!(n.contains("the answer wins"));
        assert_eq!(answers_note(&[]), "");
        assert_eq!(with_answers("Ari Demento", &[("What?".into(), "open Rudimental".into())]), "Ari Demento open Rudimental");
    }

    #[test]
    fn puzzles_start_with_the_smart_brain() {
        assert!(needs_reasoning("Solve the first number"));
        assert!(needs_reasoning("risolvi il puzzle"));
        assert!(!needs_reasoning("Make a new game"));
        assert!(!needs_reasoning("click the solver tab"));
    }

    #[test]
    fn escalated_commands_give_the_smart_brain_more_room() {
        // The smart brain as the first brain (a drawing, a custom-drawn window): normal cap.
        assert!(!smart_escalated(false, 0, 0));
        // Handed over by the fast or the vision brain, or a reasoning task: raised.
        assert!(smart_escalated(false, 2, 0));
        assert!(smart_escalated(false, 0, 1));
        assert!(smart_escalated(true, 0, 0));
        const { assert!(ESCALATED_SMART_THINKING_CAP > SMART_THINKING_CAP) };
        // Overthinking twice still lifts the cap, never below the raised one.
        assert_eq!(lifted_cap(SMART_THINKING_CAP, SMART_THINKING_CAP), SMART_THINKING_CAP * 4);
        assert_eq!(lifted_cap(1000, ESCALATED_SMART_THINKING_CAP), ESCALATED_SMART_THINKING_CAP);
    }

    #[test]
    fn drawing_requests_are_recognised() {
        assert!(is_drawing("Draw square"));
        assert!(is_drawing("draw a house with a door"));
        assert!(is_drawing("disegna un quadrato"));
        assert!(is_drawing("make a flowchart of the login"));
        assert!(!is_drawing("open the drawer"));
        assert!(!is_drawing("withdraw 20 euros"));
        assert!(!is_drawing("open Excalidraw"));
    }

    #[test]
    fn failed_tasks_are_no_recipes() {
        assert!(reports_failure("done: Could not open Search Console; the tab is still on \"Introduzione\"."));
        assert!(reports_failure("done: I can't find an app called Rudimental"));
        assert!(!reports_failure("done: Started a new Extreme game"));
    }

    #[test]
    fn open_x_is_a_click_when_no_app_is_called_x() {
        let apps = |n: &str| ["google chrome", "chrome", "safari"].contains(&n);
        assert!(reflex_before_launch("apri Rendimento", apps));
        assert!(reflex_before_launch("open performance", apps));
        assert!(!reflex_before_launch("open Chrome", apps));
        assert!(reflex_before_launch("click save", apps));
    }

    #[test]
    fn a_missing_app_points_at_a_close_match_on_screen() {
        let link = UiNode { id: 7, role: "Link".into(), name: "Rendimento".into(), enabled: true, actionable: true, ..Default::default() };
        let snap = Snapshot { window_title: "Search Console".into(), root: UiNode { id: 0, role: "Window".into(), children: vec![link], ..Default::default() }, node_count: 2 };
        assert!(open_failed_note("Rendimenti", &snap).contains("Link \"Rendimento\"#7"));
        let n = open_failed_note("Spotify", &snap);
        assert!(n.contains("ask the user") && n.contains("can't find an app called \"Spotify\""));
    }

    #[test]
    fn a_done_summary_quotes_what_should_be_on_screen() {
        assert_eq!(quoted_claims("Clicked it; the title now reads \"Canvas: blue clicked\"."), ["Canvas: blue clicked"]);
        assert_eq!(quoted_claims("The page shows \u{201c}Account created\u{201d}"), ["Account created"]);
        assert!(quoted_claims("Clicked the blue square.").is_empty());
        assert!(quoted_claims("Replaced \"cat\" with \"dog\" in the document.").is_empty());
        assert!(quoted_claims("Fixed the typo \"youre\" to \"your\".").is_empty());
        assert!(quoted_claims("The document now reads \"milk ↵ eggs ↵ bread\"").is_empty());
    }

    #[test]
    fn a_planned_step_is_used_only_for_the_same_words() {
        assert!(same_words("Write a short greeting for my friend Marco.", "write a short greeting for my friend marco"));
        assert!(same_words("Open  Chrome!", "open chrome."));
        assert!(!same_words("Write a short greeting for my friend.", "Write a short greeting for my friend Marco."));
        assert!(!same_words("Select the four.", "Select the fourth."));
    }

    #[test]
    fn complete_sounding_partials_can_be_planned_ahead() {
        // What the live loop requires (besides a pause) before planning ahead.
        assert_eq!(unfinished("Write the word banana in capital letters."), None);
        assert!(unfinished("Write a short greeting for").is_some());
        assert!(unfinished("Write the word banana in capital letter").is_some());
    }

    #[test]
    fn waits_for_the_rest_of_an_unfinished_sentence() {
        assert_eq!(unfinished("Select the square above"), Some(HOLD_UNPUNCTUATED));
        assert_eq!(unfinished("Open Chrome and"), Some(HOLD_CONNECTOR));
        assert_eq!(unfinished("Select the four, then."), Some(HOLD_CONNECTOR));
        assert_eq!(unfinished("Move the card to the..."), Some(HOLD_CONNECTOR));
        assert_eq!(unfinished("Seleziona la casella sopra la."), Some(HOLD_CONNECTOR));
        assert_eq!(unfinished("Select the square above it."), None);
        assert_eq!(unfinished("Open Chrome?"), None);
    }

    #[test]
    fn a_command_without_its_object_waits_longer() {
        for t in ["Go to", "Go to.", "go to the", "Open", "Open the", "search for", "Please type", "Vai su", "Apri", "apri la", "Cerca", "Scrivi.", "and then open"] {
            assert_eq!(unfinished(t), Some(HOLD_COMMAND), "{t}");
        }
        // Complete commands keep their (short or no) wait.
        assert_eq!(unfinished("Go to excalidraw.com."), None);
        assert_eq!(unfinished("Open Figma."), None);
        assert_eq!(unfinished("Apri Excalidraw."), None);
        assert_eq!(unfinished("Go back."), None);
        assert_eq!(unfinished("Open the"), Some(HOLD_COMMAND));
        assert_eq!(unfinished("Open the door of the"), Some(HOLD_CONNECTOR));
        assert!(!bare_command("go to the settings page and"));
    }

    #[test]
    fn unaddressed_speech_leans_towards_acting() {
        let n = unaddressed_note(Some("\"Can you search for Wingsuit?\" -> done Search field shows \"Wingsuit\""));
        assert!(n.contains("right after the last command (\"Can you search for Wingsuit?\""));
        assert!(n.contains("most likely the user's next instruction"));
        assert!(n.contains("Reply only ignore if"));
        assert!(!unaddressed_note(None).contains("last command"));
    }

    #[test]
    fn stop_words_interrupt_everything_else_queues() {
        assert!(is_stop("Stop."));
        assert!(is_stop("wait"));
        assert!(is_stop("Fermati!"));
        assert!(is_stop("no no stop"));
        assert!(!is_stop("open a new tab"));
        assert!(!is_stop("stop the music player app and open spotify"));
        assert!(is_stop("Wait, stop!"));
        assert!(is_stop("Cancel that."));
        assert!(is_stop("Stop it, please"));
        assert!(is_stop("never mind"));
        assert!(is_stop("Can you stop?"));
        // Instructions that contain a stop word queue.
        assert!(!is_stop("Can you cancel?"));
        assert!(!is_stop("Can you cancel with the king and Rook?"));
        assert!(!is_stop("stop the music"));
        assert!(!is_stop("wait for the page"));
        assert!(!is_stop(""));
    }

    #[test]
    fn multi_line_tool_xml_becomes_one_action() {
        let mut x = XmlLines::default();
        assert_eq!(x.feed("<invoke name=\"wait\">"), None);
        assert_eq!(x.feed("<parameter name=\"ms\">2000</parameter>"), None);
        assert_eq!(x.feed("</invoke>").as_deref(), Some("wait 2000"));
        assert_eq!(x.feed("click_at 10 20").as_deref(), Some("click_at 10 20"));
        assert_eq!(x.feed("<invoke name=\"click_at\">"), None);
        assert_eq!(x.feed("412 230"), None);
        assert_eq!(x.feed("</invoke>").as_deref(), Some("click_at 412 230"));
    }
    #[test]
    fn is_container_spares_controls() {
        assert!(super::is_container("Document") && super::is_container("Pane") && super::is_container("Group"));
        assert!(!super::is_container("MenuItem") && !super::is_container("Button") && !super::is_container("Hyperlink"));
    }

    #[test]
    fn a_kept_session_hears_the_commands_it_missed() {
        // The smart brain typed x² (command 2); the vision brain then did
        // "log of x" (3) and answered the integral question (4); now "make
        // an integral" (5).
        let recent: VecDeque<(u64, String)> =
            [(1, "\"type y=x\" -> done"), (2, "\"make the x squared\" -> done"), (3, "\"log of x\" -> done"), (4, "\"integral from 1 to infinity\" -> diverges")]
                .into_iter()
                .map(|(n, r)| (n, r.to_string()))
                .collect();
        let missed = recap(&recent, 5, 2, false).unwrap();
        assert!(missed.starts_with("Since your last turn"));
        assert!(missed.contains("log of x") && missed.contains("infinity"));
        assert!(!missed.contains("squared") && !missed.contains("y=x"));
        // Nothing missed: nothing said. A fresh session hears everything.
        assert_eq!(recap(&recent, 5, 4, false), None);
        assert_eq!(recap(&VecDeque::new(), 1, 0, true), None);
        let all = recap(&recent, 5, 4, true).unwrap();
        assert!(all.starts_with("Earlier commands") && all.contains("y=x") && all.contains("infinity"));
    }

    #[test]
    fn limits_the_done_breaks() {
        let did = |s: &str| vec![s.to_string()];
        // sudoku.com: told not to, it used a hint and said so.
        assert_eq!(
            broken_limit("Solve the first number without using hands Solve the first number without using any hints", &did("Used another hint, which filled in an 8 at row 4, column 5.")),
            Some(("without using any hints".into(), "hint".into()))
        );
        assert!(broken_limit("close the tab but don't save", &did("Saved and closed the tab.")).is_some());
        // Kept to it, and said so.
        assert_eq!(broken_limit("solve it without hints", &did("Filled in a 4 without a hint.")), None);
        assert_eq!(broken_limit("close the window without saving", &did("Closed the window; the changes weren't saved.")), None);
        // No limit.
        assert_eq!(broken_limit("use a hint", &did("Used a hint.")), None);
        // Steps count too.
        assert!(broken_limit("move the file, don't delete anything", &["click \"Delete\"".to_string()]).is_some());
    }
}
