//! The action language.
//!
//! The model answers with one action per line. Lines are parsed and executed the
//! moment they finish streaming, instead of waiting for the whole reply.
//!
//! ```text
//! click 12          activate element 12 (Invoke/Toggle/Select, else mouse click)
//! double_click 12
//! right_click 12
//! focus 12
//! type 7 hello      focus element 7 and type the rest of the line
//! set 7 hello       replace element 7's value directly
//! key ctrl+s        press a key combination
//! wait 300          pause, in milliseconds
//! say Saved.        message for the user
//! done Saved.       task finished
//! ```

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Click(usize),
    DoubleClick(usize),
    RightClick(usize),
    Focus(usize),
    Type { id: usize, text: String },
    Set { id: usize, text: String },
    Key(Vec<String>),
    Wait(u64),
    Say(String),
    Done(String),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("unknown action `{0}`")]
    UnknownVerb(String),
    #[error("`{0}` needs an element id")]
    MissingId(String),
    #[error("`{0}` is not an element id")]
    BadId(String),
    #[error("`{0}` needs an argument")]
    MissingArg(String),
}

/// Parse one line. Blank lines, comments (`#`, `//`) and code fences return `None`.
pub fn parse_line(line: &str) -> Option<Result<Action, ParseError>> {
    let line = line.trim().trim_start_matches(['-', '*']).trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with("//") || line.starts_with("```") {
        return None;
    }
    let (verb, rest) = match line.split_once(char::is_whitespace) {
        Some((v, r)) => (v, r.trim()),
        None => (line, ""),
    };
    let verb_lc = verb.to_ascii_lowercase();
    Some(parse_verb(&verb_lc, rest))
}

fn parse_verb(verb: &str, rest: &str) -> Result<Action, ParseError> {
    let id_only = |rest: &str| parse_id(verb, rest.split_whitespace().next());
    let id_and_text = |rest: &str| -> Result<(usize, String), ParseError> {
        let (id, text) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        Ok((parse_id(verb, Some(id).filter(|s| !s.is_empty()))?, unquote(text.trim())))
    };
    match verb {
        "click" => Ok(Action::Click(id_only(rest)?)),
        "double_click" | "doubleclick" => Ok(Action::DoubleClick(id_only(rest)?)),
        "right_click" | "rightclick" => Ok(Action::RightClick(id_only(rest)?)),
        "focus" => Ok(Action::Focus(id_only(rest)?)),
        "type" => id_and_text(rest).map(|(id, text)| Action::Type { id, text }),
        "set" => id_and_text(rest).map(|(id, text)| Action::Set { id, text }),
        "key" | "keys" | "press" => {
            if rest.is_empty() {
                return Err(ParseError::MissingArg(verb.into()));
            }
            Ok(Action::Key(rest.split('+').map(|k| k.trim().to_ascii_lowercase()).collect()))
        }
        "wait" => rest
            .trim_end_matches("ms")
            .trim()
            .parse()
            .map(Action::Wait)
            .map_err(|_| ParseError::MissingArg(verb.into())),
        "say" => Ok(Action::Say(unquote(rest))),
        "done" => Ok(Action::Done(unquote(rest))),
        other => Err(ParseError::UnknownVerb(other.into())),
    }
}

fn parse_id(verb: &str, token: Option<&str>) -> Result<usize, ParseError> {
    let token = token.ok_or_else(|| ParseError::MissingId(verb.into()))?;
    token
        .trim_matches(['[', ']', '#'])
        .parse()
        .map_err(|_| ParseError::BadId(token.into()))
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

    #[test]
    fn parses_actions() {
        assert_eq!(p("click 12"), Action::Click(12));
        assert_eq!(p("click [12]"), Action::Click(12));
        assert_eq!(p("- type 7 \"hello world\""), Action::Type { id: 7, text: "hello world".into() });
        assert_eq!(p("set 3 abc"), Action::Set { id: 3, text: "abc".into() });
        assert_eq!(p("key Ctrl+Shift+S"), Action::Key(vec!["ctrl".into(), "shift".into(), "s".into()]));
        assert_eq!(p("wait 250ms"), Action::Wait(250));
        assert_eq!(p("done Saved."), Action::Done("Saved.".into()));
    }

    #[test]
    fn skips_noise_and_reports_errors() {
        assert!(parse_line("").is_none());
        assert!(parse_line("```").is_none());
        assert!(parse_line("# plan").is_none());
        assert_eq!(parse_line("click").unwrap(), Err(ParseError::MissingId("click".into())));
        assert_eq!(parse_line("fly 3").unwrap(), Err(ParseError::UnknownVerb("fly".into())));
    }
}
