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
    pub children: Vec<UiNode>,
}

/// A snapshot of one window.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub window_title: String,
    pub root: UiNode,
    pub node_count: usize,
}

/// Limits for rendering a snapshot into prompt text.
#[derive(Debug, Clone, Copy)]
pub struct RenderOptions {
    pub max_nodes: usize,
    pub max_name_chars: usize,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self { max_nodes: 600, max_name_chars: 80 }
    }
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
    /// before copying a number. Unnamed, non-interactive containers are flattened.
    pub fn render(&self, opts: RenderOptions) -> String {
        let mut out = String::new();
        let mut emitted = 0usize;
        let _ = writeln!(out, "Window: {}", truncate(&self.window_title, 120));
        render_node(&self.root, 0, opts, &mut emitted, &mut out);
        if emitted >= opts.max_nodes {
            let _ = writeln!(out, "... (tree truncated at {} elements)", opts.max_nodes);
        }
        out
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
        // The element's name contains what the model wrote ("Clear entr" -> "Clear entry")...
        let contains: Vec<&UiNode> =
            nodes.iter().copied().filter(|n| role_ok(n) && !name.is_empty() && normalize(&n.name).contains(&name)).collect();
        if let Some(r) = pick(contains, "loose match") {
            return r;
        }
        // ...or the model wrote more than the name ("Save button" -> "Save").
        let contained: Vec<&UiNode> = nodes
            .iter()
            .copied()
            .filter(|n| {
                let nn = normalize(&n.name);
                role_ok(n) && nn.len() >= 3 && name.contains(&nn)
            })
            .collect();
        if let Some(r) = pick(contained, "loose match") {
            return r;
        }
        let close: Vec<&UiNode> = nodes
            .iter()
            .copied()
            .filter(|n| role_ok(n) && !n.name.is_empty() && edit_distance(&normalize(&n.name), &name) <= 2)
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

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != *cb)).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

fn render_node(node: &UiNode, depth: usize, opts: RenderOptions, emitted: &mut usize, out: &mut String) {
    if *emitted >= opts.max_nodes {
        return;
    }
    let interesting = !node.name.trim().is_empty() || node.actionable || node.editable || node.focused;
    let skip = !interesting && NOISE_ROLES.contains(&node.role.as_str());
    let child_depth = if skip { depth } else { depth + 1 };

    if !skip {
        *emitted += 1;
        let _ = write!(out, "{}{}", " ".repeat(depth), node.role);
        let name = node.name.trim();
        if !name.is_empty() {
            let _ = write!(out, " \"{}\"", truncate(&name.replace(['\n', '\r'], " "), opts.max_name_chars));
        }
        if !STATIC_ROLES.contains(&node.role.as_str()) {
            let _ = write!(out, " #{}", node.id);
        }
        if node.secret {
            out.push_str(" (secret)");
        }
        if !node.enabled {
            out.push_str(" (disabled)");
        }
        if node.focused {
            out.push_str(" (focused)");
        }
        out.push('\n');
    }
    for child in &node.children {
        render_node(child, child_depth, opts, emitted, out);
    }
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
    fn renders_name_first() {
        let text = calc().render(RenderOptions::default());
        assert_eq!(
            text,
            "Window: Calculator\nWindow \"Calculator\" #0\n Text \"Display is 0\"\n Button \"One\" #3\n Button \"Two\" #4\n Button \"Clear entry\" #5\n Button \"Clear\" #6\n"
        );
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
}
