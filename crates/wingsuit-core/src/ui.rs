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

impl Snapshot {
    /// Render as indented lines: `[12] Button "Save"`. Unnamed, non-interactive
    /// containers are flattened away to keep the prompt small.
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
        let _ = write!(out, "{}[{}] {}", "  ".repeat(depth), node.id, node.role);
        let name = node.name.trim();
        if !name.is_empty() {
            let _ = write!(out, " \"{}\"", truncate(&name.replace(['\n', '\r'], " "), opts.max_name_chars));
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

    fn node(id: usize, role: &str, name: &str, children: Vec<UiNode>) -> UiNode {
        UiNode { id, role: role.into(), name: name.into(), enabled: true, children, ..Default::default() }
    }

    #[test]
    fn flattens_unnamed_panes() {
        let snap = Snapshot {
            window_title: "Notepad".into(),
            root: node(0, "Window", "Notepad", vec![node(1, "Pane", "", vec![node(2, "Button", "Save", vec![])])]),
            node_count: 3,
        };
        let text = snap.render(RenderOptions::default());
        assert_eq!(text, "Window: Notepad\n[0] Window \"Notepad\"\n  [2] Button \"Save\"\n");
    }
}
