//! The action language.
//!
//! The model answers with one action per line. Lines are parsed and executed the
//! moment they finish streaming, instead of waiting for the whole reply.
//!
//! Elements are targeted by name *and* id: `"Seven"#45`. Ids are precise but a
//! small model easily copies the id of the neighbouring line; the name lets the
//! executor catch that (see [`crate::ui::Snapshot::resolve`]). Accepted forms:
//! `"Seven"#45`, `Button "Seven"#45`, `"Seven"`, `#45`, `45`.
//!
//! ```text
//! click "Save"#12          activate (Invoke/Toggle/Select, else mouse click)
//! double_click "File"#3
//! right_click "File"#3
//! focus "Search"#7
//! type "Search"#7 hello    focus the element and type the rest of the line
//!                          ("↵" types a new line: milk↵eggs)
//! set "Search"#7 hello     replace the element's value directly
//! key ctrl+s               press a key combination
//! wait 300                 pause, in milliseconds
//! expand "Files"#12        show a collapsed list in full in the next snapshot
//! read "Notes"#3           show a text field's whole text (read alone: every field's)
//! look                     ask for a screenshot of the window next step
//! click_at 412 230         pixel actions, in screenshot coordinates (vision):
//! double_click_at 412 230  click, double click, right click, hover, drag from
//! right_click_at 412 230   one point to another, scroll (positive = up), and
//! hover 412 230            type into whatever has focus
//! drag 100 200 300 200
//! scroll 412 230 -3
//! type_text hello
//! say Saved.               message for the user
//! expect Display is 56     text that will appear when the task worked; checked
//!                          locally from live UI events instead of another model call
//! done Saved.              task finished
//! ignore                   the speech wasn't for Wingsuit (background audio); offered
//!                          only in the note on speech heard without the wake phrase,
//!                          and refused by the engine for anything said to Wingsuit
//! ```

/// Which element an action refers to, as written by the model.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Target {
    pub id: Option<usize>,
    pub name: Option<String>,
    pub role: Option<String>,
}

impl Target {
    pub fn id(id: usize) -> Self {
        Self { id: Some(id), ..Default::default() }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(r) = &self.role {
            write!(f, "{r} ")?;
        }
        if let Some(n) = &self.name {
            write!(f, "\"{n}\"")?;
        }
        if let Some(id) = self.id {
            write!(f, "#{id}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Click(Target),
    DoubleClick(Target),
    RightClick(Target),
    Focus(Target),
    Type { target: Target, text: String },
    Set { target: Target, text: String },
    Key(Vec<String>),
    Wait(u64),
    /// Show a collapsed container in full next time.
    Expand(Target),
    /// Show a text field's whole text from now on; `None`: every field's.
    Read(Option<Target>),
    /// Ask for a screenshot next step.
    Look,
    /// Ask for a sharp close-up around this screenshot point next step.
    Zoom(f32, f32),
    ClickAt(f32, f32),
    DoubleClickAt(f32, f32),
    RightClickAt(f32, f32),
    Hover(f32, f32),
    Drag(f32, f32, f32, f32),
    /// Mouse wheel at a point: positive notches scroll up.
    Scroll(f32, f32, i32),
    /// Type into whatever has keyboard focus.
    TypeText(String),
    /// The fast model hands the task to the smart, vision-capable one.
    Escalate,
    /// Ask the user a question and continue with their answer.
    Ask(String),
    /// Launch an app by name and continue in its window.
    OpenApp(String),
    /// Bring an open window to the front and continue there.
    SwitchTo(String),
    /// A reusable tip about the current app, remembered for next time.
    Learn(String),
    Say(String),
    /// Text that should appear on screen once the task succeeded.
    Expect(String),
    Done(String),
}

impl Action {
    pub fn target(&self) -> Option<&Target> {
        match self {
            Action::Click(t) | Action::DoubleClick(t) | Action::RightClick(t) | Action::Focus(t) => Some(t),
            Action::Type { target, .. } | Action::Set { target, .. } => Some(target),
            Action::Expand(t) => Some(t),
            Action::Read(t) => t.as_ref(),
            _ => None,
        }
    }
}

/// What happened when a backend ran an action.
#[derive(Debug)]
pub enum Outcome {
    Ok,
    Say(String),
    Expect(String),
    /// Show this container in full in the next snapshot.
    Expand(usize),
    /// Show this field's whole text from now on (`None`: every field's).
    Read(Option<usize>),
    /// Send a screenshot next step.
    Look,
    /// Hand the task to the smart model.
    Escalate,
    /// Ask the user and continue with the answer.
    Ask(String),
    /// Launch this app; the engine continues in its window.
    OpenApp(String),
    /// Switch to this window; the engine continues there.
    SwitchTo(String),
    /// Remember this tip about the current app.
    Learn(String),
    Done(String),
}

impl Outcome {
    /// The outcome of an action that only talks to the engine (say, done,
    /// look, read...), the same on every platform. `target` is the element id
    /// resolved from the action's target. `None`: the backend has to act.
    /// Zoom answers Look (the engine takes the close-up itself).
    pub fn of_meta(action: &Action, target: Option<usize>) -> Option<Result<Outcome, &'static str>> {
        Some(Ok(match action {
            Action::Say(t) => Outcome::Say(t.clone()),
            Action::Expect(t) => Outcome::Expect(t.clone()),
            Action::Expand(_) => return Some(target.map(Outcome::Expand).ok_or("expand needs a target")),
            Action::Read(t) => Outcome::Read(t.as_ref().and(target)),
            Action::Look | Action::Zoom(..) => Outcome::Look,
            Action::Escalate => Outcome::Escalate,
            Action::Ask(q) => Outcome::Ask(q.clone()),
            Action::OpenApp(n) => Outcome::OpenApp(n.clone()),
            Action::SwitchTo(q) => Outcome::SwitchTo(q.clone()),
            Action::Learn(t) => Outcome::Learn(t.clone()),
            Action::Done(t) => Outcome::Done(t.clone()),
            _ => return None,
        }))
    }
}
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseError {
    /// Not an action at all: the model wrote prose. Callers should ignore it.
    #[error("not an action")]
    Prose,
    #[error("`{0}` needs a target like \"Name\"#12")]
    MissingTarget(String),
    #[error("`{0}` needs an argument")]
    MissingArg(String),
}

const VERBS: &[&str] = &[
    "click", "double_click", "doubleclick", "right_click", "rightclick", "focus", "type", "set", "key", "keys", "press", "expand", "look", "zoom", "click_at",
    "double_click_at", "right_click_at", "hover", "drag", "scroll", "type_text", "escalate", "ask", "open_app", "switch_to", "learn",
    "wait", "say", "expect", "done", "read", "ignore",
];

/// The summary of `ignore`: speech heard without the wake phrase that wasn't
/// an instruction (a video, the TV, someone else talking).
pub const IGNORED: &str = "(not meant for me)";

/// Parse one line. Blank lines, comments (`#`, `//`) and code fences return `None`.
pub fn parse_line(line: &str) -> Option<Result<Action, ParseError>> {
    let line = line.trim();
    // Models trained on tool calling sometimes write
    // <invoke name="click_at">412 230</invoke>: read it as "click_at 412 230".
    let unwrapped;
    let line = if let Some(rest) = line.strip_prefix("<invoke name=\"") {
        let (name, rest) = rest.split_once('"')?;
        let args = rest.trim_start_matches('>').trim_end_matches("</invoke>");
        let args = args.trim().trim_start_matches("<parameter").trim();
        unwrapped = format!("{name} {args}");
        unwrapped.as_str()
    } else if line.starts_with("</") || line.starts_with("<function_calls") || line.starts_with("<parameter") {
        return None;
    } else {
        line
    };
    // (also ": set …": a stray separator some replies start their lines with)
    let line = line.trim().trim_start_matches(['-', '*', '>', ':']).trim();
    if line.is_empty() || line.starts_with("# ") || line.starts_with("//") || line.starts_with("```") {
        return None;
    }
    // The verb is the leading word; tolerate "click_at(412, 230)" and "key: ctrl+z".
    let end = line.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(line.len());
    let (verb, rest) = line.split_at(end);
    let rest = rest.trim().trim_start_matches([':', '(']).trim_end_matches(')').trim();
    let verb = verb.to_ascii_lowercase();
    if !VERBS.contains(&verb.as_str()) {
        return Some(Err(ParseError::Prose));
    }
    Some(parse_verb(&verb, rest))
}

/// Typed text is one line in the action language: "↵" (how snapshots show
/// a field's line breaks) stands for a new line.
fn lines(text: &str) -> String {
    text.replace(" ↵ ", "\n").replace('↵', "\n")
}

fn parse_verb(verb: &str, rest: &str) -> Result<Action, ParseError> {
    // For verbs that take only a target, an unquoted non-numeric rest is a name:
    // `click Clear entry` (handy for voice and the command line).
    let target_only = |rest: &str| {
        parse_target(rest)
            .map(|(t, _)| t)
            .or_else(|| (!rest.trim().is_empty()).then(|| Target { name: Some(unquote(rest)), ..Default::default() }))
            .ok_or_else(|| ParseError::MissingTarget(verb.into()))
    };
    let target_and_text = |rest: &str| {
        parse_target(rest).map(|(t, text)| (t, unquote(text))).ok_or_else(|| ParseError::MissingTarget(verb.into()))
    };
    match verb {
        "click" => Ok(Action::Click(target_only(rest)?)),
        "double_click" | "doubleclick" => Ok(Action::DoubleClick(target_only(rest)?)),
        "right_click" | "rightclick" => Ok(Action::RightClick(target_only(rest)?)),
        "focus" => Ok(Action::Focus(target_only(rest)?)),
        "expand" => Ok(Action::Expand(target_only(rest)?)),
        "read" if rest.is_empty() || rest.eq_ignore_ascii_case("all") => Ok(Action::Read(None)),
        "read" => Ok(Action::Read(Some(target_only(rest)?))),
        "look" | "screenshot" => Ok(Action::Look),
        "zoom" => {
            let n = numbers(rest);
            let [x, y] = n[..] else { return Err(ParseError::MissingArg(verb.into())) };
            Ok(Action::Zoom(x, y))
        }
        "escalate" => Ok(Action::Escalate),
        "ask" if !rest.is_empty() => Ok(Action::Ask(unquote(rest))),
        "ask" => Err(ParseError::MissingArg(verb.into())),
        "open_app" if !rest.is_empty() => Ok(Action::OpenApp(unquote(rest))),
        "switch_to" if !rest.is_empty() => Ok(Action::SwitchTo(unquote(rest))),
        "open_app" | "switch_to" => Err(ParseError::MissingArg(verb.into())),
        "learn" if !rest.is_empty() => Ok(Action::Learn(unquote(rest))),
        "learn" => Err(ParseError::MissingArg(verb.into())),
        "click_at" | "double_click_at" | "right_click_at" | "hover" => {
            let n = numbers(rest);
            let [x, y] = n[..] else { return Err(ParseError::MissingArg(verb.into())) };
            Ok(match verb {
                "click_at" => Action::ClickAt(x, y),
                "double_click_at" => Action::DoubleClickAt(x, y),
                "right_click_at" => Action::RightClickAt(x, y),
                _ => Action::Hover(x, y),
            })
        }
        "drag" => {
            let n = numbers(rest);
            let [x1, y1, x2, y2] = n[..] else { return Err(ParseError::MissingArg(verb.into())) };
            Ok(Action::Drag(x1, y1, x2, y2))
        }
        "scroll" => {
            // scroll 412 230 -3 | scroll 412 230 down 3
            let down = rest.to_ascii_lowercase().contains("down");
            let n = numbers(rest);
            let (x, y, amount) = match n[..] {
                [x, y, a] => (x, y, a as i32),
                [x, y] => (x, y, 3),
                _ => return Err(ParseError::MissingArg(verb.into())),
            };
            let amount = if down { -amount.abs() } else if rest.to_ascii_lowercase().contains("up") { amount.abs() } else { amount };
            Ok(Action::Scroll(x, y, amount))
        }
        "type_text" if !rest.is_empty() => Ok(Action::TypeText(lines(&unquote(rest)))),
        "type_text" => Err(ParseError::MissingArg(verb.into())),
        "type" => target_and_text(rest).map(|(target, text)| Action::Type { target, text: lines(&text) }),
        "set" => target_and_text(rest).map(|(target, text)| Action::Set { target, text: lines(&text) }),
        "key" | "keys" | "press" => {
            if rest.is_empty() {
                return Err(ParseError::MissingArg(verb.into()));
            }
            Ok(Action::Key(rest.split('+').map(|k| k.trim().to_ascii_lowercase()).collect()))
        }
        // "wait: the display..." is prose that happens to start with a verb.
        "wait" => rest.trim_end_matches("ms").trim().parse().map(Action::Wait).map_err(|_| ParseError::Prose),
        "say" => Ok(Action::Say(unquote(rest))),
        "expect" if !rest.is_empty() => Ok(Action::Expect(unquote(rest))),
        "expect" => Err(ParseError::MissingArg(verb.into())),
        "done" => Ok(Action::Done(unquote(rest))),
        "ignore" => Ok(Action::Done(IGNORED.into())),
        _ => Err(ParseError::Prose),
    }
}

/// Parse a target at the start of `s`; returns it and the remaining text.
/// Forms: `[Role] "Name"[#id]`, `#id`, `id`.
fn parse_target(s: &str) -> Option<(Target, &str)> {
    let s = s.trim_start();
    let mut t = Target::default();
    let mut rest = s;

    // Optional role word directly followed by a quoted name: Button "OK"
    if let Some((word, after)) = rest.split_once(char::is_whitespace)
        && word.chars().all(|c| c.is_ascii_alphabetic())
        && after.trim_start().starts_with('"')
    {
        t.role = Some(word.to_string());
        rest = after.trim_start();
    }
    if let Some(after_quote) = rest.strip_prefix('"') {
        let end = after_quote.find('"')?;
        t.name = Some(after_quote[..end].to_string());
        rest = after_quote[end + 1..].trim_start();
    }
    // Optional id: #12 or a bare number (bare only when there was no name).
    let id_token: String = rest.chars().take_while(|c| *c == '#' || *c == '[' || c.is_ascii_digit() || *c == ']').collect();
    let digits: String = id_token.chars().filter(char::is_ascii_digit).collect();
    if !digits.is_empty() && (t.name.is_none() || id_token.starts_with('#')) {
        t.id = digits.parse().ok();
        rest = &rest[id_token.len()..];
    }
    if t.id.is_none() && t.name.is_none() {
        return None;
    }
    Some((t, rest.trim_start()))
}

/// Numbers in "412 230", "(412, 230)", "x=412 y=230".
fn numbers(s: &str) -> Vec<f32> {
    s.split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .filter(|t| !t.is_empty() && t != &"-" && t != &".")
        .filter_map(|t| t.parse().ok())
        .collect()
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\''))) {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn meta_outcomes() {
        let a = |l: &str| parse_line(l).unwrap().unwrap();
        assert!(matches!(Outcome::of_meta(&a("say hi"), None), Some(Ok(Outcome::Say(t))) if t == "hi"));
        assert!(matches!(Outcome::of_meta(&a("zoom 10 20"), None), Some(Ok(Outcome::Look))));
        assert!(matches!(Outcome::of_meta(&a("expand \"Menu\"#3"), Some(3)), Some(Ok(Outcome::Expand(3)))));
        assert_eq!(Outcome::of_meta(&a("expand \"Menu\"#3"), None).unwrap().unwrap_err(), "expand needs a target");
        assert!(matches!(Outcome::of_meta(&a("read"), Some(4)), Some(Ok(Outcome::Read(None)))));
        assert!(matches!(Outcome::of_meta(&a("read \"Body\"#4"), Some(4)), Some(Ok(Outcome::Read(Some(4))))));
        assert!(Outcome::of_meta(&a("click \"OK\"#1"), Some(1)).is_none());
        assert!(Outcome::of_meta(&a("wait 100"), None).is_none());
    }

    #[test]
    fn ignore_is_a_done_that_says_not_for_me() {
        assert_eq!(parse_line("ignore"), Some(Ok(Action::Done(IGNORED.into()))));
    }

    use super::*;

    #[test]
    fn a_bare_id_from_a_screenshot_tag_is_a_target() {
        assert_eq!(parse_line("click #12"), Some(Ok(Action::Click(Target::id(12)))));
        assert!(matches!(parse_line("set #7 hello"), Some(Ok(Action::Set { .. }))));
    }

    fn p(s: &str) -> Action {
        parse_line(s).unwrap().unwrap()
    }
    fn named(name: &str, id: Option<usize>) -> Target {
        Target { id, name: Some(name.into()), role: None }
    }

    #[test]
    fn parses_targets() {
        assert_eq!(p("click 12"), Action::Click(Target::id(12)));
        assert_eq!(p("click #12"), Action::Click(Target::id(12)));
        assert_eq!(p("click \"Seven\"#45"), Action::Click(named("Seven", Some(45))));
        assert_eq!(p("click \"Seven\" #45"), Action::Click(named("Seven", Some(45))));
        assert_eq!(p("click \"Seven\""), Action::Click(named("Seven", None)));
        assert_eq!(p("click Clear entry"), Action::Click(named("Clear entry", None)));
        assert_eq!(
            p("click Button \"OK\"#3"),
            Action::Click(Target { id: Some(3), name: Some("OK".into()), role: Some("Button".into()) })
        );
    }

    #[test]
    fn parses_text_actions() {
        assert_eq!(p("type 7 hello world"), Action::Type { target: Target::id(7), text: "hello world".into() });
        assert_eq!(
            p("type \"Search\"#7 \"hello world\""),
            Action::Type { target: named("Search", Some(7)), text: "hello world".into() }
        );
        // A name followed by a bare number: the number is text, not an id.
        assert_eq!(p("type \"Search\" 42"), Action::Type { target: named("Search", None), text: "42".into() });
        assert_eq!(p("set \"Path\"#3 C:\\temp"), Action::Set { target: named("Path", Some(3)), text: "C:\\temp".into() });
    }

    #[test]
    fn parses_other_actions() {
        assert_eq!(p("key Ctrl+Shift+S"), Action::Key(vec!["ctrl".into(), "shift".into(), "s".into()]));
        assert_eq!(p("wait 250ms"), Action::Wait(250));
        assert_eq!(p("done Saved."), Action::Done("Saved.".into()));
        assert_eq!(p("expect \"Display is 56\""), Action::Expect("Display is 56".into()));
        assert_eq!(p("click_at 412 230"), Action::ClickAt(412.0, 230.0));
        assert_eq!(p("click_at (412, 230)"), Action::ClickAt(412.0, 230.0));
        assert_eq!(p("drag 10 20 300 400"), Action::Drag(10.0, 20.0, 300.0, 400.0));
        assert_eq!(p("scroll 5 6 down 2"), Action::Scroll(5.0, 6.0, -2));
        assert_eq!(p("scroll 5 6 -3"), Action::Scroll(5.0, 6.0, -3));
        assert_eq!(p("type_text 7"), Action::TypeText("7".into()));
        assert_eq!(p("look"), Action::Look);
        assert_eq!(p("zoom 412 230"), Action::Zoom(412.0, 230.0));
        assert_eq!(p("click_at(412, 230)"), Action::ClickAt(412.0, 230.0));
        assert_eq!(p("key: ctrl+z"), Action::Key(vec!["ctrl".into(), "z".into()]));
        assert_eq!(p("<invoke name=\"click_at\">660 229</invoke>"), Action::ClickAt(660.0, 229.0));
        assert_eq!(p("<invoke name=\"key\">8</invoke>"), Action::Key(vec!["8".into()]));
        assert!(parse_line("</invoke>").is_none());
        assert_eq!(p("ask Which chat?"), Action::Ask("Which chat?".into()));
        assert_eq!(p("open_app Google Chrome"), Action::OpenApp("Google Chrome".into()));
        assert_eq!(p("switch_to \"WhatsApp - Google Chrome\""), Action::SwitchTo("WhatsApp - Google Chrome".into()));
    }

    #[test]
    fn prose_and_errors() {
        assert!(parse_line("").is_none());
        assert!(parse_line("```").is_none());
        assert_eq!(parse_line("The display already shows 84.").unwrap(), Err(ParseError::Prose));
        assert_eq!(parse_line("wait: previous steps already entered it").unwrap(), Err(ParseError::Prose));
        assert_eq!(parse_line("click").unwrap(), Err(ParseError::MissingTarget("click".into())));
    }

    #[test]
    fn new_lines_and_stray_colons() {
        assert_eq!(
            parse_line(r##"set "Text area"#159 milk↵eggs↵bread"##).unwrap().unwrap(),
            Action::Set { target: Target { id: Some(159), name: Some("Text area".into()), role: None }, text: "milk\neggs\nbread".into() }
        );
        assert_eq!(parse_line("type_text a ↵ b").unwrap().unwrap(), Action::TypeText("a\nb".into()));
        assert!(matches!(parse_line(": key enter").unwrap().unwrap(), Action::Key(_)));
    }

    #[test]
    fn read_one_field_or_all() {
        assert_eq!(parse_line("read").unwrap().unwrap(), Action::Read(None));
        assert_eq!(parse_line("read all").unwrap().unwrap(), Action::Read(None));
        assert_eq!(
            parse_line(r##"read "Notes"#3"##).unwrap().unwrap(),
            Action::Read(Some(Target { id: Some(3), name: Some("Notes".into()), role: None }))
        );
    }
}
