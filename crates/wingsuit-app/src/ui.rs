//! The window's look: its colours, its type scale and the pieces every page
//! is built from (pills, key caps, grouped rows, sections, the level meter).
//! Colours and sizes are the design boards' (design/export).

use gpui_kit::*;

use crate::{checks, logo};

/// The page, the cards on it and their hairlines.
pub const BG: u32 = 0x141414;
pub const SURFACE: u32 = 0x1b1b1b;
pub const LINE: u32 = 0x2a2a2a;
/// Text: primary, secondary, and labels and hints.
pub const TEXT: u32 = 0xf5f5f4;
pub const MUTED: u32 = 0xa8a29e;
pub const FAINT: u32 = 0x78716c;
/// Going well, waiting for the user, gone wrong.
pub const MINT: u32 = 0x9ee6c9;
pub const AMBER: u32 = 0xf0cd6e;
pub const ROSE: u32 = 0xf4a3a3;

/// The pages' column: this wide at most, in the middle of the window.
pub const COLUMN: f32 = 600.0;

// ---- type -------------------------------------------------------------------

/// Display: 40/46 medium (the welcome line).
pub fn display(text: &str) -> Div {
    div().text_size(px(40.0)).line_height(px(46.0)).font_weight(FontWeight::MEDIUM).child(text.to_string())
}

/// Headline: 30/36 medium, centred (a setup page's heading).
pub fn headline(text: impl Into<SharedString>) -> Div {
    div().text_size(px(30.0)).line_height(px(36.0)).font_weight(FontWeight::MEDIUM).text_center().child(text.into())
}

/// Title: 22/28 medium.
pub fn title(text: impl Into<SharedString>) -> Div {
    div().text_size(px(22.0)).line_height(px(28.0)).font_weight(FontWeight::MEDIUM).child(text.into())
}

/// Body: 14/21, secondary.
pub fn body(text: impl Into<SharedString>) -> Div {
    div().text_size(px(14.0)).line_height(px(21.0)).text_color(rgb(MUTED)).child(text.into())
}

/// Small: 12/17, faint.
pub fn small(text: impl Into<SharedString>) -> Div {
    div().text_size(px(12.0)).line_height(px(17.0)).text_color(rgb(FAINT)).child(text.into())
}

/// Label: 11/15 medium, upper case, faint (section names, "Step 2 of 7").
pub fn label(text: &str) -> Div {
    div().text_size(px(11.0)).line_height(px(15.0)).font_weight(FontWeight::MEDIUM).text_color(rgb(FAINT)).child(text.to_uppercase())
}

// ---- the logo ---------------------------------------------------------------

/// The logo, `height` pixels tall, in `color`.
pub fn logo_mark(height: f32, color: u32) -> Svg {
    svg().path(logo::ASSET).w(px(height * 544.0 / 580.0)).h(px(height)).text_color(rgb(color))
}

/// The app icon as a tile: the dark logo on white, its corners on the
/// icon's grid.
pub fn logo_tile(size: f32) -> Div {
    div().flex().items_center().justify_center().size(px(size)).rounded(px(size * 185.0 / 824.0)).bg(rgb(0xffffff)).child(logo_mark(size * 0.58, 0x1c1c1c))
}

// ---- pills and keys ---------------------------------------------------------

/// What a status pill says about its state.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    /// Ready, allowed, installed, listening: mint.
    Ok,
    /// Not ready, checking, paused: grey.
    Neutral,
    /// Waiting for the user: amber.
    Ask,
    /// Not listening, a failure: rose.
    Error,
}

impl Tone {
    /// (fill, dot, text)
    fn colors(self) -> (u32, u32, u32) {
        match self {
            Tone::Ok => (0x17362b, MINT, MINT),
            Tone::Neutral => (0x2a2a2a, FAINT, 0xd6d3d1),
            Tone::Ask => (0x3a3320, AMBER, AMBER),
            Tone::Error => (0x3a2224, ROSE, ROSE),
        }
    }
}

/// A status pill: a dot and a word, coloured by its tone.
pub fn pill(text: impl Into<SharedString>, tone: Tone) -> Div {
    let (fill, dot, ink) = tone.colors();
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(7.0))
        .h(px(24.0))
        .pl(px(10.0))
        .pr(px(11.0))
        .rounded_full()
        .bg(rgb(fill))
        .text_color(rgb(ink))
        .text_size(px(13.0))
        .child(div().size(px(6.0)).rounded_full().bg(rgb(dot)))
        .child(text.into())
}

/// One key cap: a dark key with a heavier bottom edge.
pub fn key_cap(name: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .min_w(px(26.0))
        .h(px(26.0))
        .px(px(8.0))
        .rounded(px(6.0))
        .bg(rgb(0x262626))
        .border_1()
        .border_b_2()
        .border_color(rgb(0x363636))
        .font_weight(FontWeight::MEDIUM)
        .text_size(px(12.0))
        .line_height(px(16.0))
        .text_color(rgb(TEXT))
        .child(name.into())
}

/// A shortcut as key caps joined by "+".
pub fn key_chips(keys: &[u16]) -> Div {
    let mut row = div().flex().flex_none().gap(px(6.0)).items_center();
    if keys.is_empty() {
        return row.child(small("No shortcut"));
    }
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            row = row.child(div().text_size(px(13.0)).text_color(rgb(FAINT)).child("+"));
        }
        row = row.child(key_cap(checks::key_name(*k)));
    }
    row
}

// ---- cards, rows, sections --------------------------------------------------

/// A card: a step lighter than the page, with a hairline round it.
pub fn card() -> Div {
    div().flex().flex_col().rounded(px(12.0)).bg(rgb(SURFACE)).border_1().border_color(rgb(LINE))
}

/// One row of a group: what it is and a line about it on the left; add the
/// control (a switch, a pill, buttons) as its last child.
pub fn row(name: impl Into<SharedString>, detail: impl Into<SharedString>) -> Div {
    let detail: SharedString = detail.into();
    let mut text = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(div().text_size(px(14.0)).line_height(px(20.0)).font_weight(FontWeight::MEDIUM).child(name.into()));
    if !detail.is_empty() {
        text = text.child(div().text_size(px(13.0)).line_height(px(18.0)).text_color(rgb(MUTED)).child(detail));
    }
    div().flex().items_center().gap_4().px_5().py(px(14.0)).child(text)
}

/// A row's controls, side by side at its end.
pub fn controls() -> Div {
    div().flex().flex_none().items_center().gap_2()
}

/// Rows in one card, a hairline between them.
pub fn group(rows: impl IntoIterator<Item = Div>) -> Div {
    let mut c = card();
    for (i, r) in rows.into_iter().enumerate() {
        c = c.child(if i > 0 { r.border_t_1().border_color(rgb(LINE)) } else { r });
    }
    c
}

/// A named part of a page: its label, then what's in it.
pub fn section(name: &str, content: impl IntoElement) -> Div {
    div().flex().flex_col().gap(px(10.0)).child(div().px_1().child(label(name))).child(content)
}

/// A level meter: `level` (0..1) of its segments lit.
pub fn meter(level: f32) -> Div {
    const SEGMENTS: usize = 36;
    let lit = (level.clamp(0.0, 1.0) * SEGMENTS as f32).round() as usize;
    let mut row = div().flex().items_center().gap(px(3.0)).h(px(22.0));
    for i in 0..SEGMENTS {
        // Louder is brighter; the last few run amber.
        let color = if i >= lit {
            0x2a2a2a
        } else if i >= SEGMENTS - 5 {
            AMBER
        } else {
            MINT
        };
        row = row.child(div().flex_1().h_full().rounded(px(2.0)).bg(rgb(color)));
    }
    row
}

/// "just now", "3 min ago", "2 h ago".
pub fn ago(since: std::time::Duration) -> String {
    match since.as_secs() {
        0..=9 => "just now".into(),
        s @ 10..=59 => format!("{s} s ago"),
        s @ 60..=3599 => format!("{} min ago", s / 60),
        s => format!("{} h ago", s / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::ago;
    use std::time::Duration;

    #[test]
    fn times_ago() {
        assert_eq!(ago(Duration::from_secs(3)), "just now");
        assert_eq!(ago(Duration::from_secs(42)), "42 s ago");
        assert_eq!(ago(Duration::from_secs(185)), "3 min ago");
        assert_eq!(ago(Duration::from_secs(7300)), "2 h ago");
    }
}
