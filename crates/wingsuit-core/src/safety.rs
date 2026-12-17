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

/// An action that could end Wingsuit's own processes, and what decides it.
/// Refused outright, never confirmed: a "yes" can't make the agent quit itself
/// (it once force-quit its own processes in Activity Monitor after two yeses).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfRisk {
    /// It names Wingsuit itself ("Quit Wingsuit", `killall wingsuit`).
    Always,
    /// It quits the app in front, or ends the processes selected in a process
    /// manager: refused when that app is Wingsuit or a selected row is.
    Quits,
}

/// Buttons and menu items that quit an app or end processes.
const ENDS: &[&str] = &[
    "quit", "force quit", "quit process", "force quit process", "stop", "end task", "end process", "end process tree", "kill", "terminate", "exit",
    "termina attività", "termina processo", "forza uscita", "esci", "chiudi",
];

/// Whether `text` names one of Wingsuit's own processes, as Activity Monitor
/// or Task Manager shows them: "wingsuit", "Wingsuit", "wingsuit-app",
/// "wingsuit.exe", "Wingsuit (3)" (the overlay host and speech helpers run the
/// same executable).
pub fn names_wingsuit(text: &str) -> bool {
    let t = text.to_lowercase();
    t.match_indices("wingsuit").any(|(i, m)| {
        let before = t[..i].chars().next_back();
        let after = t[i + m.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// Activity Monitor, Task Manager or macOS's Force Quit window (app name as the
/// backend reports it, lowercase; window title).
pub fn is_process_manager(app: &str, title: &str) -> bool {
    let t = title.to_lowercase();
    matches!(app, "activity monitor" | "monitoraggio attività" | "taskmgr" | "task manager" | "gestione attività" | "loginwindow")
        || t.contains("force quit applications")
        || t.contains("uscita forzata")
}

/// Typed text that is a command ending Wingsuit (`killall wingsuit`,
/// `taskkill /im wingsuit.exe`, `Stop-Process -Name wingsuit`).
fn kills_wingsuit(text: &str) -> bool {
    let t = text.to_lowercase();
    names_wingsuit(&t) && ["kill", "pkill", "killall", "taskkill", "tskill", "stop-process", "quit app", "quit application"].iter().any(|k| has_words(&t, k))
}

/// Whether this action could end Wingsuit, and what decides it. `target` is
/// the element it acts on (for pixel clicks, the one under the point); `root`
/// the window's tree. Pure and cheap: almost every action returns `None`, and
/// only the rest makes the caller read the app name or the selection.
pub fn self_risk(action: &Action, target: Option<&UiNode>, root: &UiNode) -> Option<SelfRisk> {
    match action {
        Action::Type { text, .. } | Action::Set { text, .. } | Action::TypeText(text) => kills_wingsuit(text).then_some(SelfRisk::Always),
        Action::Click(_) | Action::DoubleClick(_) | Action::ClickAt(..) | Action::DoubleClickAt(..) => {
            let name = target?.name.trim().trim_end_matches(['…', '.']).trim().to_lowercase();
            let ends = |n: &str| ENDS.iter().any(|w| n == *w || n.starts_with(&format!("{w} ")));
            if ends(&name) && names_wingsuit(&name) {
                Some(SelfRisk::Always)
            } else if ends(&name) {
                Some(SelfRisk::Quits)
            } else {
                None
            }
        }
        Action::Key(keys) => {
            let mut k: Vec<String> = keys
                .iter()
                .map(|k| match k.to_lowercase().as_str() {
                    "command" | "meta" | "win" | "super" => "cmd".to_string(),
                    "option" | "opt" => "alt".to_string(),
                    "control" => "ctrl".to_string(),
                    "return" => "enter".to_string(),
                    "del" => "delete".to_string(),
                    other => other.to_string(),
                })
                .collect();
            k.sort();
            let k: Vec<&str> = k.iter().map(String::as_str).collect();
            let quits = matches!(k.as_slice(), ["cmd", "q"] | ["ctrl", "q"] | ["alt", "f4"] | ["alt", "cmd", "q"] | ["alt", "e"] | ["delete"]);
            // Enter accepts an open "quit this process?" confirmation.
            let confirms = k == ["enter"] && has_quit_confirmation(root);
            (quits || confirms).then_some(SelfRisk::Quits)
        }
        _ => None,
    }
}

/// A "quit / end this process?" confirmation is open (its buttons are in the tree).
fn has_quit_confirmation(n: &UiNode) -> bool {
    let name = n.name.trim().to_lowercase();
    (n.role == "Button" && matches!(name.as_str(), "force quit" | "end process" | "forza uscita" | "termina processo")) || n.children.iter().any(has_quit_confirmation)
}

/// An open "quit / end this process?" confirmation that names one of
/// Wingsuit's processes ("Do you really want to quit “wingsuit”?"): its
/// window has no selected rows to read, so the text is the evidence.
pub fn confirmation_names_wingsuit(root: &UiNode) -> bool {
    fn names(n: &UiNode) -> bool {
        (n.role != "Button" && names_wingsuit(&n.name)) || n.children.iter().any(names)
    }
    has_quit_confirmation(root) && names(root)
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
    fn own_process_names() {
        for name in ["wingsuit", "Wingsuit", "wingsuit-app", "wingsuit.exe", "Wingsuit (3)", "Quit Wingsuit", "wingsuit __wingsuit-overlay-host"] {
            assert!(names_wingsuit(name), "{name}");
        }
        for name in ["wingsuits", "Safari", "mywingsuit", ""] {
            assert!(!names_wingsuit(name), "{name}");
        }
    }

    #[test]
    fn actions_that_could_end_wingsuit() {
        let root = UiNode::default();
        let click = Action::Click(Target::id(1));
        let key = |k: &[&str]| Action::Key(k.iter().map(|s| s.to_string()).collect());
        // Activity Monitor: cmd+option+q is Quit Process.
        assert_eq!(self_risk(&key(&["cmd", "option", "q"]), None, &root), Some(SelfRisk::Quits));
        assert_eq!(self_risk(&key(&["alt", "cmd", "q"]), None, &root), Some(SelfRisk::Quits));
        assert_eq!(self_risk(&key(&["cmd", "q"]), None, &root), Some(SelfRisk::Quits));
        assert_eq!(self_risk(&key(&["Alt", "F4"]), None, &root), Some(SelfRisk::Quits));
        assert_eq!(self_risk(&key(&["delete"]), None, &root), Some(SelfRisk::Quits));
        assert_eq!(self_risk(&key(&["cmd", "a"]), None, &root), None);
        assert_eq!(self_risk(&key(&["enter"]), None, &root), None);
        let sheet = UiNode { children: vec![btn("Cancel"), btn("Force Quit"), btn("Quit")], ..Default::default() };
        assert_eq!(self_risk(&key(&["return"]), None, &sheet), Some(SelfRisk::Quits));
        // Activity Monitor's confirmation names the process in its text.
        let text = |s: &str| UiNode { role: "Text".into(), name: s.into(), ..Default::default() };
        let alert = |who: &str| UiNode { children: vec![text(&format!("Do you really want to quit “{who}”?")), btn("Quit"), btn("Force Quit"), btn("Cancel")], ..Default::default() };
        assert!(confirmation_names_wingsuit(&alert("wingsuit")));
        assert!(confirmation_names_wingsuit(&alert("wingsuit-app")));
        assert!(!confirmation_names_wingsuit(&alert("Safari")));
        assert!(!confirmation_names_wingsuit(&UiNode { children: vec![text("Wingsuit"), btn("Save")], ..Default::default() }));
        // Buttons and menu items.
        for name in ["Force Quit", "Quit", "End task", "Quit Process…", "Stop"] {
            assert_eq!(self_risk(&click, Some(&btn(name)), &root), Some(SelfRisk::Quits), "{name}");
        }
        assert_eq!(self_risk(&click, Some(&btn("Quit Wingsuit")), &root), Some(SelfRisk::Always));
        assert_eq!(self_risk(&Action::ClickAt(1.0, 2.0), Some(&btn("Force Quit")), &root), Some(SelfRisk::Quits));
        assert_eq!(self_risk(&click, Some(&btn("Quitting tips")), &root), None);
        assert_eq!(self_risk(&click, Some(&btn("Save")), &root), None);
        // Typed commands.
        assert_eq!(self_risk(&Action::TypeText("killall wingsuit↵".into()), None, &root), Some(SelfRisk::Always));
        assert_eq!(self_risk(&Action::TypeText("taskkill /im wingsuit.exe /f".into()), None, &root), Some(SelfRisk::Always));
        assert_eq!(self_risk(&Action::TypeText("killall Safari".into()), None, &root), None);
        assert_eq!(self_risk(&Action::TypeText("Wingsuit is insane".into()), None, &root), None);
    }

    #[test]
    fn process_managers() {
        assert!(is_process_manager("activity monitor", "Activity Monitor (All Processes)"));
        assert!(is_process_manager("taskmgr", "Task Manager"));
        assert!(is_process_manager("loginwindow", "Force Quit Applications"));
        assert!(!is_process_manager("safari", "Activity Monitor - Wikipedia"));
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
