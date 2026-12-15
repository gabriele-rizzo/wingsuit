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
//! set "Search"#7 hello     replace the element's value directly
//! key ctrl+s               press a key combination
//! wait 300                 pause, in milliseconds
//! expand "Files"#12        show a collapsed list in full in the next snapshot
//! say Saved.               message for the user
//! expect Display is 56     text that will appear when the task worked; checked
//!                          locally from live UI events instead of another model call
//! done Saved.              task finished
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

#[derive(Debug, Clone, PartialEq, Eq)]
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
            _ => None,
        }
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
    "click", "double_click", "doubleclick", "right_click", "rightclick", "focus", "type", "set", "key", "keys", "press", "expand",
    "wait", "say", "expect", "done",
];

/// Parse one line. Blank lines, comments (`#`, `//`) and code fences return `None`.
pub fn parse_line(line: &str) -> Option<Result<Action, ParseError>> {
    let line = line.trim().trim_start_matches(['-', '*', '>']).trim();
    if line.is_empty() || line.starts_with("# ") || line.starts_with("//") || line.starts_with("```") {
        return None;
    }
    let (verb, rest) = match line.split_once(char::is_whitespace) {
        Some((v, r)) => (v, r.trim()),
        None => (line, ""),
    };
    let verb = verb.to_ascii_lowercase();
    if !VERBS.contains(&verb.as_str()) {
        return Some(Err(ParseError::Prose));
    }
    Some(parse_verb(&verb, rest))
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
        "type" => target_and_text(rest).map(|(target, text)| Action::Type { target, text }),
        "set" => target_and_text(rest).map(|(target, text)| Action::Set { target, text }),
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
    use super::*;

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
    }

    #[test]
    fn prose_and_errors() {
        assert!(parse_line("").is_none());
        assert!(parse_line("```").is_none());
        assert_eq!(parse_line("The display already shows 84.").unwrap(), Err(ParseError::Prose));
        assert_eq!(parse_line("wait: previous steps already entered it").unwrap(), Err(ParseError::Prose));
        assert_eq!(parse_line("click").unwrap(), Err(ParseError::MissingTarget("click".into())));
    }
}
