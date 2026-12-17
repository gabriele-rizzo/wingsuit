//! Accessibility-tree snapshot shared by every platform backend.

use std::fmt::Write;

/// Screen rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn center(&self) -> (i32, i32) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }

    pub fn is_empty(&self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }
}

/// One element of the tree. `id` indexes into the backend's element table and is
/// what the model refers to in actions.
#[derive(Debug, Clone, Default)]
pub struct UiNode {
    pub id: usize,
    /// Platform role, e.g. "Button", "Edit", "MenuItem".
    pub role: String,
    pub name: String,
    pub rect: Rect,
    pub enabled: bool,
    pub focused: bool,
    /// Password/secure field: its name is kept, nothing else is ever sent.
    pub secret: bool,
    /// The element supports a direct "activate" action (Invoke/Toggle/Select/Expand).
    pub actionable: bool,
    /// The element accepts text.
    pub editable: bool,
    /// What's written in a text field or document (empty for everything
    /// else, and always empty for secret fields). Backends cap it at
    /// [`MAX_VALUE_CHARS`]; rendering shortens it further.
    pub value: String,
    pub children: Vec<UiNode>,
}

/// A snapshot of one window.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub window_title: String,
    pub root: UiNode,
    pub node_count: usize,
}

/// Instructions that are about what's written ("replace cat with dog", "fix
/// the typo", "what does it say") start with every field's text shown, so
/// the model doesn't need a `read` round trip first.
pub fn task_reads_text(instruction: &str) -> bool {
    const CUES: &[&str] = &[
        "replace", "rewrite", "reword", "rephrase", "proofread", "typo", "spelling", "grammar", "correct the", "fix the text", "edit the text",
        "what does it say", "what's written", "what is written", "read me", "read it", "read the", "summar", "translate", "copy the text",
        "the text", "the field", "the fields", "the form", "fill in", "fill out", "check the", "sostituisci", "correggi", "riscrivi", "traduci",
        "riassumi", "leggi", "il testo", "compila",
    ];
    let t = instruction.to_lowercase();
    CUES.iter().any(|c| t.contains(c))
}

/// Longest field text a backend keeps (for local checks); the prompt shows
/// [`RenderOptions::max_value_chars`] of it.
pub const MAX_VALUE_CHARS: usize = 4000;

/// A field's text, capped for storage (backends call this).
pub fn cap_value(v: &str) -> String {
    if v.chars().count() > MAX_VALUE_CHARS { v.chars().take(MAX_VALUE_CHARS).collect() } else { v.to_string() }
}

/// Which text fields' contents a snapshot shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FieldText {
    /// Only the focused field's text; other fields say `(has text)`.
    #[default]
    Focused,
    /// Every field's text.
    All,
}

/// Limits for rendering a snapshot into prompt text.
#[derive(Debug, Clone)]
pub struct RenderOptions {
    pub max_nodes: usize,
    pub max_name_chars: usize,
    /// A text field's contents are shown up to this many characters...
    pub max_value_chars: usize,
    /// ...or this many for fields the model asked to `read`.
    pub max_read_chars: usize,
    /// Which fields show their text.
    pub field_text: FieldText,
    /// Fields the model asked to `read` in full (shown whatever `field_text` says).
    pub read: std::collections::HashSet<usize>,
    /// Runs of more than this many same-role siblings are collapsed...
    pub collapse_over: usize,
    /// ...to this many, plus a "… N more (expand #id)" line.
    pub collapse_to: usize,
    /// Containers the model asked to see in full (`expand`).
    pub expanded: std::collections::HashSet<usize>,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            max_nodes: 600,
            max_name_chars: 60,
            max_value_chars: 120,
            max_read_chars: 2000,
            field_text: FieldText::Focused,
            read: Default::default(),
            collapse_over: 12,
            collapse_to: 8,
            expanded: Default::default(),
        }
    }
}

/// One rendered line: its indentation depth, its text, and the label of the
/// nearest rendered ancestor (used to say where a change happened).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    depth: usize,
    text: String,
    parent: Option<String>,
}

/// Container roles that add nothing when unnamed; their children are hoisted.
const NOISE_ROLES: &[&str] = &["Pane", "Group", "Custom", "Document", "Separator", "Thumb"];
/// Static roles: shown for context but without an id (nothing to act on).
const STATIC_ROLES: &[&str] = &["Text", "Image", "Separator"];

/// A resolved target: the id to act on, plus a note when the model's id and
/// name disagreed or the name was matched loosely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub id: usize,
    pub note: Option<String>,
}

impl Snapshot {
    /// Render as indented lines, name first and id last: `Button "Save" #12`.
    /// Putting the name before the id makes the model read the label it means
    /// before copying a number. Lean by default: unnamed containers are
    /// flattened, unnamed or duplicate static text is dropped, and long runs of
    /// same-role siblings are collapsed (the model can `expand` them).
    pub fn render(&self, opts: RenderOptions) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "Window: {}", truncate(&self.window_title, 120));
        let lines = self.lines(&opts);
        let truncated = lines.len() >= opts.max_nodes;
        for l in lines {
            let _ = writeln!(out, "{}{}", " ".repeat(l.depth), l.text);
        }
        if truncated {
            let _ = writeln!(out, "... (tree truncated at {} elements)", opts.max_nodes);
        }
        out
    }

    fn lines(&self, opts: &RenderOptions) -> Vec<Line> {
        let mut lines = Vec::new();
        render_node(&self.root, 0, None, opts, &mut lines);
        lines
    }

    /// What changed between `prev` (the screen the model already has) and this
    /// snapshot, as `+`/`-` lines with where they are. `None` when a full
    /// snapshot would be clearer: a different window, or more than half changed.
    /// Requires stable ids across snapshots.
    pub fn diff_from(&self, prev: &Snapshot, opts: &RenderOptions) -> Option<String> {
        if prev.root.id != self.root.id {
            return None;
        }
        let old = prev.lines(opts);
        let new = self.lines(opts);
        let mut remaining: Vec<&Line> = old.iter().collect();
        let mut added = Vec::new();
        for l in &new {
            if let Some(i) = remaining.iter().position(|o| o.text == l.text) {
                remaining.swap_remove(i);
            } else {
                added.push(l);
            }
        }
        let removed = remaining;
        let changes = added.len() + removed.len();
        if changes == 0 {
            return Some(String::new());
        }
        if changes * 2 > new.len().max(1) || changes > 120 {
            return None;
        }
        let mut out = String::new();
        for l in removed {
            let _ = writeln!(out, "- {}", l.text);
        }
        for l in added {
            match &l.parent {
                Some(p) => {
                    let _ = writeln!(out, "+ {}  (in {p})", l.text);
                }
                None => {
                    let _ = writeln!(out, "+ {}", l.text);
                }
            }
        }
        Some(out)
    }

    pub fn find(&self, id: usize) -> Option<&UiNode> {
        fn walk(n: &UiNode, id: usize) -> Option<&UiNode> {
            if n.id == id {
                return Some(n);
            }
            n.children.iter().find_map(|c| walk(c, id))
        }
        walk(&self.root, id)
    }

    /// The innermost element under a screen point (what a pixel click hits,
    /// when the tree shows it).
    pub fn node_at(&self, (x, y): (i32, i32)) -> Option<&UiNode> {
        fn walk(n: &UiNode, x: i32, y: i32) -> Option<&UiNode> {
            let inside = !n.rect.is_empty() && (n.rect.left..n.rect.right).contains(&x) && (n.rect.top..n.rect.bottom).contains(&y);
            // Children can stick out of their parent (menus): look inside all.
            n.children.iter().rev().find_map(|c| walk(c, x, y)).or(inside.then_some(n))
        }
        walk(&self.root, x, y)
    }

    fn all(&self) -> Vec<&UiNode> {
        fn walk<'a>(n: &'a UiNode, out: &mut Vec<&'a UiNode>) {
            out.push(n);
            n.children.iter().for_each(|c| walk(c, out));
        }
        let mut v = Vec::with_capacity(self.node_count);
        walk(&self.root, &mut v);
        v
    }

    /// Resolve a model-written target. The name is trusted over the id: a small
    /// model's typical slip is copying the neighbouring line's id, and a wrong id
    /// is still a valid id, so without the name the mistake would be silent.
    ///
    /// 1. name + id agree -> id
    /// 2. name matches exactly one element (role-filtered if given) -> that one,
    ///    noting a disagreeing id
    /// 3. several matches -> the given id if it's among them, else the single
    ///    interactive one, else an error listing candidates
    /// 4. no exact match -> loose match (prefix/contains, then edit distance <= 2)
    /// 5. id only -> id
    pub fn resolve(&self, t: &crate::action::Target) -> Result<Resolved, String> {
        let Some(name) = t.name.as_deref().map(normalize) else {
            let id = t.id.ok_or("no target")?;
            return self.find(id).map(|_| Resolved { id, note: None }).ok_or_else(|| format!("#{id} is not in the snapshot"));
        };
        // The model wrote the element's type as its name ("Edit"#452 for an
        // unnamed `Edit #452`): the id is what it meant, not a menu named "Edit".
        if let Some(n) = t.id.and_then(|id| self.find(id))
            && n.name.trim().is_empty()
            && normalize(&n.role) == name
        {
            return Ok(Resolved { id: n.id, note: None });
        }
        let nodes = self.all();
        let role_ok = |n: &UiNode| t.role.as_deref().is_none_or(|r| n.role.eq_ignore_ascii_case(r));
        let pick = |cands: Vec<&UiNode>, how: &str| -> Option<Result<Resolved, String>> {
            match cands.len() {
                0 => None,
                1 => Some(Ok(Resolved { id: cands[0].id, note: self.note(t, cands[0].id, how) })),
                _ => {
                    if let Some(id) = t.id.filter(|id| cands.iter().any(|c| c.id == *id)) {
                        return Some(Ok(Resolved { id, note: None }));
                    }
                    let interactive: Vec<_> = cands.iter().filter(|c| c.actionable || c.editable).collect();
                    if interactive.len() == 1 {
                        return Some(Ok(Resolved { id: interactive[0].id, note: self.note(t, interactive[0].id, how) }));
                    }
                    let list: Vec<String> = cands.iter().take(5).map(|c| label(c)).collect();
                    Some(Err(format!("\"{name}\" is ambiguous: {}", list.join(", "))))
                }
            }
        };

        let exact: Vec<&UiNode> = nodes.iter().copied().filter(|n| role_ok(n) && normalize(&n.name) == name).collect();
        if let Some(r) = pick(exact, "") {
            return r;
        }
        // Another app's word for the same button ("One" for "1", "Multiply by"
        // for "Multiply"): as good as exact.
        let aliases = crate::reflex::aliases_of(&name);
        let aliased: Vec<&UiNode> = nodes.iter().copied().filter(|n| role_ok(n) && aliases.contains(&normalize(&n.name))).collect();
        if let Some(r) = pick(aliased, "") {
            return r;
        }
        // The element's name contains what the model wrote ("Clear entr" -> "Clear entry")...
        let contains: Vec<&UiNode> =
            nodes.iter().copied().filter(|n| role_ok(n) && !name.is_empty() && normalize(&n.name).contains(&name)).collect();
        if let Some(r) = pick(contains, "loose match") {
            return r;
        }
        // ...or the model wrote more than the name ("Save button" -> "Save"):
        // whole words, at least half of what it wrote. Not "Gabriele" inside a
        // file path that happens to contain it.
        let words = |s: &str| s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_owned).collect::<Vec<_>>();
        let written = words(&name);
        let contained: Vec<&UiNode> = nodes
            .iter()
            .copied()
            .filter(|n| {
                let nw = words(&normalize(&n.name));
                role_ok(n)
                    && nw.iter().map(|w| w.len()).sum::<usize>() >= 3
                    && nw.len() * 2 >= written.len()
                    && written.windows(nw.len().max(1)).any(|win| win == nw.as_slice())
            })
            .collect();
        if let Some(r) = pick(contained, "loose match") {
            return r;
        }
        // A typo-level guess never overrides an id that exists: "One" is two
        // edits from "Mode", but #20 was the "1" the model meant.
        if let Some(n) = t.id.and_then(|id| self.find(id)) {
            return Ok(Resolved { id: n.id, note: Some(format!("no element named \"{name}\"; used {}", label(n))) });
        }
        let max_edits = if name.chars().count() >= 5 { 2 } else { 1 };
        let close: Vec<&UiNode> = nodes
            .iter()
            .copied()
            .filter(|n| role_ok(n) && !n.name.is_empty() && crate::fuzzy::edits_within(&normalize(&n.name), &name, max_edits).is_some())
            .collect();
        if let Some(r) = pick(close, "fuzzy match") {
            return r;
        }
        match t.id.and_then(|id| self.find(id)) {
            Some(n) => Ok(Resolved { id: n.id, note: Some(format!("no element named \"{name}\"; used {}", label(n))) }),
            None => Err(format!("no element named \"{name}\"")),
        }
    }

    fn note(&self, t: &crate::action::Target, chosen: usize, how: &str) -> Option<String> {
        let mut parts = Vec::new();
        if !how.is_empty() {
            parts.push(how.to_string());
        }
        if let Some(given) = t.id.filter(|id| *id != chosen) {
            let was = self.find(given).map(label).unwrap_or_else(|| format!("#{given} (missing)"));
            parts.push(format!("name wins over #{given}, which is {was}"));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }
}

/// `Button "Seven"#45`
pub fn label(n: &UiNode) -> String {
    let name = n.name.trim();
    if name.is_empty() { format!("{}#{}", n.role, n.id) } else { format!("{} \"{}\"#{}", n.role, truncate(name, 60), n.id) }
}

fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn node_text(node: &UiNode, opts: &RenderOptions) -> String {
    let mut s = node.role.clone();
    let name = node.name.trim();
    if !name.is_empty() {
        let _ = write!(s, " \"{}\"", truncate(&name.replace(['\n', '\r'], " "), opts.max_name_chars));
    }
    if !STATIC_ROLES.contains(&node.role.as_str()) {
        let _ = write!(s, " #{}", node.id);
    }
    if node.secret {
        s.push_str(" (secret)");
    }
    if !node.enabled {
        s.push_str(" (disabled)");
    }
    if node.focused {
        s.push_str(" (focused)");
    }
    // A field's text, so the model can read what's written (and check its
    // edits): the focused field's, every field's when asked, else just a hint.
    let value = node.value.trim();
    if !node.secret && !value.is_empty() && value != name {
        let read = opts.read.contains(&node.id);
        if read || node.focused || opts.field_text == FieldText::All {
            let max = if read { opts.max_read_chars } else { opts.max_value_chars };
            let _ = write!(s, " = \"{}\"", truncate(&value.replace("\r\n", "\n").replace('\r', "\n").replace('\n', " ↵ "), max));
        } else {
            s.push_str(" (has text)");
        }
    }
    s
}

/// Rows and cells: structure only. Unnamed and inert, their children are
/// hoisted (web tables wrap every row, cell and spacer row in one).
const ROW_ROLES: &[&str] = &["DataItem", "ListItem", "TreeItem", "HeaderItem"];

/// Whether a node adds nothing on its own line.
fn is_noise(node: &UiNode, parent_name: &str) -> bool {
    let name = node.name.trim();
    let inert = !node.actionable && !node.editable && !node.focused;
    if inert && name.is_empty() && (node.children.is_empty() || NOISE_ROLES.contains(&node.role.as_str()) || STATIC_ROLES.contains(&node.role.as_str()) || ROW_ROLES.contains(&node.role.as_str())) {
        return true;
    }
    // An inert wrapper named after one of its children (a list item or table
    // cell around the link that carries the same text): the child says it.
    if inert
        && !name.is_empty()
        && (ROW_ROLES.contains(&node.role.as_str()) || NOISE_ROLES.contains(&node.role.as_str()) || node.role == "Text")
        && (node.children.iter().any(|c| normalize(&c.name) == normalize(name)) || is_children_joined(node))
    {
        return true;
    }
    // A text label that just repeats its parent's name ("Button "Save"" > "Text "Save"").
    STATIC_ROLES.contains(&node.role.as_str()) && !name.is_empty() && name.eq_ignore_ascii_case(parent_name.trim())
}

/// The name is just the children's names run together (web list items:
/// "HistoryToggle History subsection" around "History" and "Toggle History
/// subsection").
fn is_children_joined(node: &UiNode) -> bool {
    let squash = |s: &str| s.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect::<String>();
    let named: Vec<&UiNode> = node.children.iter().filter(|c| !c.name.trim().is_empty()).collect();
    named.len() >= 2 && squash(&node.name) == named.iter().map(|c| squash(&c.name)).collect::<String>()
}

fn render_node(node: &UiNode, depth: usize, parent: Option<&UiNode>, opts: &RenderOptions, lines: &mut Vec<Line>) {
    if lines.len() >= opts.max_nodes {
        return;
    }
    let parent_name = parent.map(|p| p.name.as_str()).unwrap_or("");
    let skip = is_noise(node, parent_name);
    let child_depth = if skip { depth } else { depth + 1 };
    let shown_parent = if skip { parent } else { Some(node) };
    if !skip {
        lines.push(Line { depth, text: node_text(node, opts), parent: parent.map(label) });
    }

    // Collapse long runs of same-role siblings (lists, grids, menus).
    let expanded = opts.expanded.contains(&node.id);
    let mut i = 0;
    while i < node.children.len() {
        let role = &node.children[i].role;
        let run = node.children[i..].iter().take_while(|c| &c.role == role).count();
        // Buttons are controls to use (a keypad, a toolbar), not a list to
        // skim: only very long runs of them are collapsed.
        let limit = if matches!(role.as_str(), "Button" | "CheckBox" | "RadioButton") { opts.collapse_over.max(40) } else { opts.collapse_over };
        if !expanded && run > limit {
            for (k, c) in node.children[i..i + run].iter().enumerate() {
                // keep the first few and anything focused
                if k < opts.collapse_to || c.focused || subtree_focused(c) {
                    render_node(c, child_depth, shown_parent, opts, lines);
                }
            }
            let hidden = run - opts.collapse_to;
            // An unnamed container is offered by its role ("Table"#12, which
            // the resolver maps to that element): an empty "" invited the
            // model to fill in a nearby name, and the name wins over the id.
            let name = node.name.trim();
            let shown = if name.is_empty() { node.role.as_str() } else { name };
            lines.push(Line {
                depth: child_depth,
                text: format!("… {hidden} more {role} (expand \"{}\"#{} to list them)", truncate(shown, 40), node.id),
                parent: None,
            });
        } else {
            for c in &node.children[i..i + run] {
                render_node(c, child_depth, shown_parent, opts, lines);
            }
        }
        i += run;
    }
}

fn subtree_focused(n: &UiNode) -> bool {
    n.focused || n.children.iter().any(subtree_focused)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::Target;

    fn node(id: usize, role: &str, name: &str, children: Vec<UiNode>) -> UiNode {
        UiNode { id, role: role.into(), name: name.into(), enabled: true, actionable: role == "Button", children, ..Default::default() }
    }

    fn calc() -> Snapshot {
        Snapshot {
            window_title: "Calculator".into(),
            root: node(
                0,
                "Window",
                "Calculator",
                vec![
                    node(1, "Text", "Display is 0", vec![]),
                    node(2, "Pane", "", vec![node(3, "Button", "One", vec![]), node(4, "Button", "Two", vec![])]),
                    node(5, "Button", "Clear entry", vec![]),
                    node(6, "Button", "Clear", vec![]),
                ],
            ),
            node_count: 7,
        }
    }

    fn t(name: Option<&str>, id: Option<usize>) -> Target {
        Target { id, name: name.map(Into::into), role: None }
    }

    #[test]
    fn finds_the_innermost_element_under_a_point() {
        let rect = |l, t, r, b| Rect { left: l, top: t, right: r, bottom: b };
        let mut s = calc();
        s.root.rect = rect(0, 0, 400, 600);
        s.root.children[1].rect = rect(0, 100, 400, 300);
        s.root.children[1].children[0].rect = rect(10, 110, 100, 200);
        assert_eq!(s.node_at((50, 150)).map(|n| n.id), Some(3));
        assert_eq!(s.node_at((300, 150)).map(|n| n.id), Some(2));
        assert_eq!(s.node_at((300, 500)).map(|n| n.id), Some(0));
        assert!(s.node_at((900, 900)).is_none());
    }

    #[test]
    fn renders_name_first() {
        let text = calc().render(RenderOptions::default());
        assert_eq!(
            text,
            "Window: Calculator\nWindow \"Calculator\" #0\n Text \"Display is 0\"\n Button \"One\" #3\n Button \"Two\" #4\n Button \"Clear entry\" #5\n Button \"Clear\" #6\n"
        );
    }

    #[test]
    fn a_role_written_as_name_means_the_unnamed_element() {
        let mut area = node(452, "Edit", "", vec![]);
        area.editable = true;
        let s = Snapshot {
            window_title: "TextEdit".into(),
            root: node(1, "Window", "TextEdit", vec![area, node(248, "MenuItem", "Edit", vec![])]),
            node_count: 3,
        };
        let t = |name: &str, id: Option<usize>| crate::action::Target { id, name: Some(name.into()), role: None };
        assert_eq!(s.resolve(&t("Edit", Some(452))).unwrap().id, 452);
        // Without the id, or pointing at the menu, the name still means the menu.
        assert_eq!(s.resolve(&t("Edit", None)).unwrap().id, 248);
        assert_eq!(s.resolve(&t("Edit", Some(248))).unwrap().id, 248);
    }

    #[test]
    fn only_the_focused_field_unless_asked() {
        let mut to = node(5, "Edit", "To", vec![]);
        to.editable = true;
        to.value = "marco@example.com".into();
        let mut body = node(6, "Edit", "Message", vec![]);
        body.editable = true;
        body.focused = true;
        body.value = "Ciao Marco".into();
        let s = Snapshot { window_title: "Mail".into(), root: node(1, "Window", "Mail", vec![to, body]), node_count: 3 };
        let focused = s.render(RenderOptions::default());
        assert!(focused.contains("Edit \"To\" #5 (has text)"), "{focused}");
        assert!(focused.contains("= \"Ciao Marco\""), "{focused}");
        assert!(!focused.contains("marco@example.com"), "{focused}");
        let all = s.render(RenderOptions { field_text: FieldText::All, ..Default::default() });
        assert!(all.contains("Edit \"To\" #5 = \"marco@example.com\""), "{all}");
        let mut read = std::collections::HashSet::new();
        read.insert(5);
        let one = s.render(RenderOptions { read, ..Default::default() });
        assert!(one.contains("= \"marco@example.com\""), "{one}");
        assert!(task_reads_text("replace the word cat with dog"));
        assert!(task_reads_text("Correggi il testo"));
        assert!(!task_reads_text("open the Downloads folder"));
        assert!(!task_reads_text("compute 12 times 7"));
    }

    #[test]
    fn field_text_is_shown_shortened_and_never_for_secrets() {
        let mut area = node(3, "Edit", "Text area", vec![]);
        area.editable = true;
        area.value = "milk\neggs\nbread".into();
        let mut long = node(4, "Edit", "Notes", vec![]);
        long.editable = true;
        long.value = "x".repeat(500);
        let mut pass = node(5, "Edit", "Password", vec![]);
        pass.secret = true;
        pass.value = "hunter2".into();
        let s = Snapshot { window_title: "W".into(), root: node(1, "Window", "W", vec![area, long, pass]), node_count: 4 };
        let text = s.render(RenderOptions { field_text: FieldText::All, ..Default::default() });
        assert!(text.contains("Edit \"Text area\" #3 = \"milk ↵ eggs ↵ bread\""), "{text}");
        assert!(!text.contains(&"x".repeat(200)), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[test]
    fn digit_words_and_ids_beat_fuzzy_names() {
        let s = Snapshot {
            window_title: "Calc".into(),
            root: node(1, "Window", "Calc", vec![node(20, "Button", "1", vec![]), node(30, "Button", "Mode", vec![]), node(15, "Button", "Multiply", vec![])]),
            node_count: 4,
        };
        let t = |name: &str, id: Option<usize>| crate::action::Target { id, name: Some(name.into()), role: None };
        assert_eq!(s.resolve(&t("One", Some(20))).unwrap().id, 20);
        assert_eq!(s.resolve(&t("One", None)).unwrap().id, 20);
        assert_eq!(s.resolve(&t("Multiply by", Some(99))).unwrap().id, 15);
        // No alias, no exact name: the existing id wins over a fuzzy guess.
        assert_eq!(s.resolve(&t("Moda", Some(20))).unwrap().id, 20);
        // Without an id a close name still works.
        assert_eq!(s.resolve(&t("Mode1", None)).unwrap().id, 30);
    }

    #[test]
    fn keeps_a_keypad_of_buttons_whole() {
        let keys: Vec<UiNode> = (0..20).map(|i| node(100 + i, "Button", &format!("{i}"), vec![])).collect();
        let s = Snapshot { window_title: "Calc".into(), root: node(1, "Window", "Calc", keys), node_count: 21 };
        let text = s.render(RenderOptions::default());
        assert!(text.contains("Button \"19\" #119"), "{text}");
        assert!(!text.contains("more Button"), "{text}");
    }

    #[test]
    fn collapses_long_lists_and_expands_on_request() {
        let items: Vec<UiNode> = (0..30).map(|i| node(100 + i, "ListItem", &format!("File {i}"), vec![])).collect();
        let snap = Snapshot { window_title: "X".into(), root: node(1, "List", "Files", items), node_count: 31 };
        let text = snap.render(RenderOptions::default());
        assert!(text.contains("File 7"));
        assert!(!text.contains("File 8\""));
        assert!(text.contains("… 22 more ListItem (expand \"Files\"#1 to list them)"));
        let mut opts = RenderOptions::default();
        opts.expanded.insert(1);
        assert!(snap.render(opts).contains("File 29"));
        // Unnamed: offered by role, and that resolves to the container.
        let rows: Vec<UiNode> = (0..30).map(|i| node(100 + i, "Hyperlink", &format!("Row {i}"), vec![])).collect();
        let snap = Snapshot {
            window_title: "X".into(),
            root: node(1, "Window", "X", vec![node(5, "Text", "Recent orders", vec![]), node(6, "Table", "", rows)]),
            node_count: 32,
        };
        let text = snap.render(RenderOptions::default());
        assert!(text.contains("(expand \"Table\"#6 to list them)"), "{text}");
        assert_eq!(snap.resolve(&t(Some("Table"), Some(6))).unwrap().id, 6);
    }

    #[test]
    fn drops_noise_text() {
        let snap = Snapshot {
            window_title: "X".into(),
            root: node(1, "Window", "X", vec![node(2, "Button", "Save", vec![node(3, "Text", "Save", vec![])]), node(4, "Text", "", vec![])]),
            node_count: 4,
        };
        assert_eq!(snap.render(RenderOptions::default()), "Window: X\nWindow \"X\" #1\n Button \"Save\" #2\n");
    }

    #[test]
    fn hoists_rows_and_wrappers_that_repeat_their_child() {
        let cell = node(4, "DataItem", "Volumetric clouds", vec![node(5, "Hyperlink", "Volumetric clouds", vec![])]);
        let spacer = node(6, "DataItem", "", vec![]);
        let item = node(7, "ListItem", "Issues\u{a0}(5k+)", vec![node(8, "Hyperlink", "Issues \u{a0}(5k+)", vec![])]);
        let info = node(9, "DataItem", "97 points by Ericuka", vec![node(10, "Hyperlink", "Ericuka", vec![])]);
        let row = node(3, "DataItem", "", vec![cell, spacer, item, info]);
        let snap = Snapshot { window_title: "HN".into(), root: node(1, "Window", "HN", vec![node(2, "Table", "", vec![row])]), node_count: 10 };
        let text = snap.render(RenderOptions::default());
        assert!(!text.contains("#3") && !text.contains("#4") && !text.contains("#6") && !text.contains("#7"), "{text}");
        assert!(text.contains("Hyperlink \"Volumetric clouds\" #5"), "{text}");
        assert!(text.contains("DataItem \"97 points by Ericuka\" #9"), "{text}");
        // Named after its children run together; an empty unnamed list.
        let joined = node(12, "ListItem", "HistoryToggle History subsection", vec![node(13, "Hyperlink", "History", vec![]), node(14, "Button", "Toggle History subsection", vec![])]);
        let snap = Snapshot { window_title: "W".into(), root: node(1, "List", "Contents", vec![joined, node(15, "List", "", vec![])]), node_count: 5 };
        let text = snap.render(RenderOptions::default());
        assert!(!text.contains("#12") && !text.contains("#15") && text.contains("#13") && text.contains("#14"), "{text}");
        // A selectable list item (Explorer's files) stays.
        let mut file = node(11, "ListItem", "", vec![]);
        file.actionable = true;
        let snap = Snapshot { window_title: "X".into(), root: node(1, "List", "Files", vec![file]), node_count: 2 };
        assert!(snap.render(RenderOptions::default()).contains("ListItem #11"));
    }

    #[test]
    fn diffs_only_what_changed() {
        let before = calc();
        let mut after = calc();
        after.root.children[0].name = "Display is 7".into();
        let d = after.diff_from(&before, &RenderOptions::default()).unwrap();
        assert_eq!(d, "- Text \"Display is 0\"\n+ Text \"Display is 7\"  (in Window \"Calculator\"#0)\n");
        assert_eq!(after.diff_from(&after, &RenderOptions::default()).unwrap(), "");
        // a different window -> full snapshot
        let mut other = calc();
        other.root.id = 99;
        assert!(other.diff_from(&before, &RenderOptions::default()).is_none());
    }

    #[test]
    fn name_wins_over_wrong_id() {
        let r = calc().resolve(&t(Some("One"), Some(4))).unwrap();
        assert_eq!(r.id, 3);
        assert!(r.note.unwrap().contains("name wins over #4"));
        assert_eq!(calc().resolve(&t(Some("Two"), Some(4))).unwrap(), Resolved { id: 4, note: None });
    }

    #[test]
    fn exact_beats_loose_and_ambiguity_is_reported() {
        // "Clear" matches "Clear" exactly even though "Clear entry" also contains it.
        assert_eq!(calc().resolve(&t(Some("clear"), None)).unwrap().id, 6);
        assert_eq!(calc().resolve(&t(Some("Clear entr"), None)).unwrap().id, 5);
        assert_eq!(calc().resolve(&t(Some("Tow"), None)).unwrap().id, 4); // fuzzy
        assert!(calc().resolve(&t(Some("Seven"), None)).is_err());
        assert_eq!(calc().resolve(&t(None, Some(5))).unwrap().id, 5);
    }

    #[test]
    fn a_longer_name_matches_whole_words_not_any_substring() {
        let s = Snapshot {
            window_title: "Chrome".into(),
            root: node(0, "Window", "Chrome", vec![node(749, "Button", "Gabriele", vec![]), node(12, "Button", "Save", vec![]), node(1703, "Tab", "Form", vec![])]),
            node_count: 4,
        };
        // "Save button" is the Save button...
        assert_eq!(s.resolve(&t(Some("Save button"), None)).unwrap().id, 12);
        // ...but a file path that contains "Gabriele" is not the profile button:
        // the id the model wrote wins.
        assert_eq!(s.resolve(&t(Some("file:////?/C:/Users/Gabriele/Documents/form.html"), Some(1703))).unwrap().id, 1703);
    }
}
