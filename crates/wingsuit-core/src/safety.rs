//! Which actions need the user's OK before they run.
//!
//! Clicking something that deletes, sends, pays, uninstalls or discards work
//! can't be undone, so the agent pauses and asks first. This only sees named
//! targets and key combos; pixel clicks on unnamed things aren't covered.

use crate::action::Action;
use crate::ui::UiNode;

/// Words (English and Italian) that make a click irreversible or outward-facing.
const RISKY: &[&str] = &[
    "delete", "remove", "erase", "send", "submit", "pay", "buy", "purchase", "order now", "place order", "checkout",
    "uninstall", "format", "discard", "don't save", "dont save", "do not save", "sign out", "log out", "empty recycle",
    "empty trash", "reset", "factory", "transfer", "publish", "post", "unsubscribe", "block", "report", "leave group",
    "elimina", "cancella", "rimuovi", "invia", "paga", "acquista", "compra", "ordina", "disinstalla", "formatta",
    "non salvare", "esci dall", "disconnetti", "svuota", "ripristina", "trasferisci", "pubblica", "abbandona",
];

/// Why this action needs confirmation, if it does.
pub fn needs_confirmation(action: &Action, target: Option<&UiNode>) -> Option<String> {
    match action {
        Action::Click(_) | Action::DoubleClick(_) => {
            let node = target?;
            let name = node.name.to_lowercase();
            let name = name.split(|c: char| !c.is_alphanumeric() && c != '\'').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
            RISKY
                .iter()
                .find(|w| has_words(&name, w) && !is_navigation(node, &name, w))
                .map(|_| format!("click \"{}\"", node.name.trim()))
        }
        Action::Key(keys) => {
            let k: Vec<&str> = keys.iter().map(String::as_str).collect();
            (k == ["shift", "delete"] || k == ["shift", "del"]).then(|| "shift+delete (permanent delete)".to_string())
        }
        _ => None,
    }
}

/// A link that opens a page about the risky thing rather than doing it:
/// Control Panel's "Uninstall a program", "Remove a device". The verb is
/// followed by "a"/"an"/"un"/"una" (any one, not this one). A "Delete" link
/// or button still asks.
fn is_navigation(node: &UiNode, name: &str, risky: &str) -> bool {
    node.role == "Hyperlink"
        && name.match_indices(risky).any(|(i, m)| matches!(name[i + m.len()..].split_whitespace().next(), Some("a" | "an" | "un" | "una" | "uno")))
}

/// `phrase` occurs in `text` as whole words: "More information" doesn't
/// contain "format", "Eraser" isn't "erase", "Posta in arrivo" isn't "post".
/// An apostrophe ends a word ("esci dall'account" has "esci dall").
fn has_words(text: &str, phrase: &str) -> bool {
    let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    text.match_indices(phrase).any(|(i, m)| !word(text[..i].chars().next_back()) && !word(text[i + m.len()..].chars().next()))
}

/// Whether a spoken or typed answer means yes.
pub fn is_yes(answer: &str) -> bool {
    let a = answer.trim().to_lowercase();
    let a = a.trim_matches(|c: char| !c.is_alphanumeric());
    ["yes", "y", "yeah", "yep", "ok", "okay", "sure", "confirm", "go", "go ahead", "do it", "si", "sì", "certo", "vai", "procedi", "conferma", "ok vai"]
        .iter()
        .any(|y| a == *y || a.starts_with(&format!("{y} ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::Target;

    fn btn(name: &str) -> UiNode {
        UiNode { id: 1, role: "Button".into(), name: name.into(), enabled: true, actionable: true, ..Default::default() }
    }

    #[test]
    fn flags_irreversible_clicks() {
        let click = Action::Click(Target::id(1));
        assert!(needs_confirmation(&click, Some(&btn("Delete chat"))).is_some());
        assert!(needs_confirmation(&click, Some(&btn("Invia"))).is_some());
        assert!(needs_confirmation(&click, Some(&btn("Don't Save"))).is_some());
        assert!(needs_confirmation(&click, Some(&btn("Seven"))).is_none());
        assert!(needs_confirmation(&click, Some(&btn("Settings"))).is_none());
        assert!(needs_confirmation(&click, Some(&btn("Esci dall'account"))).is_some());
        assert!(needs_confirmation(&click, Some(&btn("Empty Recycle Bin"))).is_some());
        assert!(needs_confirmation(&Action::Key(vec!["shift".into(), "delete".into()]), None).is_some());
    }

    #[test]
    fn links_to_a_page_about_it_are_navigation() {
        let click = Action::Click(Target::id(1));
        let link = |name: &str| UiNode { role: "Hyperlink".into(), ..btn(name) };
        assert!(needs_confirmation(&click, Some(&link("Uninstall a program"))).is_none());
        assert!(needs_confirmation(&click, Some(&link("Delete"))).is_some());
        assert!(needs_confirmation(&click, Some(&link("Delete this message"))).is_some());
        assert!(needs_confirmation(&click, Some(&btn("Uninstall a program"))).is_some());
    }

    #[test]
    fn whole_words_only() {
        let click = Action::Click(Target::id(1));
        for name in ["More information...", "Eraser", "Posta in arrivo", "Deleted Items", "Reporting", "Blocknote"] {
            assert!(needs_confirmation(&click, Some(&btn(name))).is_none(), "{name}");
        }
    }

    #[test]
    fn yes_answers() {
        assert!(is_yes("Yes."));
        assert!(is_yes("sì"));
        assert!(is_yes("ok vai"));
        assert!(!is_yes("no"));
        assert!(!is_yes("wait"));
    }
}
