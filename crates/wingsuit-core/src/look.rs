//! The overlays' look, shared by the macOS and Windows backends so they stay
//! the same: the live caption's states and layout, and its small glyphs.
//! Values are from design/export (boards 05 and 07) in points (macOS) or
//! pixels at 96 DPI (Windows).
//!
//! The backends draw what's here: the pill's background (macOS: the
//! system's blur under a light or dark tint; Windows: the tint alone), text
//! with their own font engine (Geist, `assets/fonts`), the glyphs from the
//! bitmaps `paint_glyph` returns (premultiplied B G R A, one `u32` per
//! pixel, as Windows' DIBs and the macOS overlay's images). Colours follow
//! the system's light or dark theme.

/// A colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub const fn hex(v: u32) -> Self {
        Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
    }

    /// 0..1 per channel.
    pub fn f32(self) -> (f32, f32, f32) {
        (self.0 as f32 / 255.0, self.1 as f32 / 255.0, self.2 as f32 / 255.0)
    }
}

/// The system's appearance: the caption follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    Dark,
    Light,
}

/// A theme's colours.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Colors {
    /// Over the system's blur (macOS), and its opacity.
    pub tint: (Rgb, f32),
    /// Without a blur (Windows), and its opacity.
    pub solid: (Rgb, f32),
    /// What's heard, done.
    pub text: Rgb,
    /// The words still being heard, "say yes", "Listening…".
    pub dim: Rgb,
    /// Hints and "Stopped".
    pub grey: Rgb,
    /// Hearing, working, done.
    pub mint: Rgb,
    /// Questions and confirmations.
    pub amber: Rgb,
    /// Failures.
    pub rose: Rgb,
    /// Key caps: their fill (and its opacity) and label.
    pub cap: (Rgb, f32),
    pub cap_text: Rgb,
}

impl Theme {
    pub fn colors(self) -> Colors {
        match self {
            Theme::Dark => Colors {
                tint: (Rgb::hex(0x0f0f0f), 0.38),
                solid: (Rgb::hex(0x1a1a1b), 0.94),
                text: Rgb::hex(0xf5f5f4),
                dim: Rgb::hex(0x8a847f),
                grey: Rgb::hex(0xb3aea9),
                mint: Rgb::hex(0x9ee6c9),
                amber: Rgb::hex(0xf0cd6e),
                rose: Rgb::hex(0xf4a3a3),
                cap: (Rgb::hex(0xffffff), 0.12),
                cap_text: Rgb::hex(0xe7e5e4),
            },
            Theme::Light => Colors {
                tint: (Rgb::hex(0xffffff), 0.42),
                solid: (Rgb::hex(0xf6f6f7), 0.94),
                text: Rgb::hex(0x1c1917),
                dim: Rgb::hex(0x8a847f),
                grey: Rgb::hex(0x57534e),
                mint: Rgb::hex(0x047857),
                amber: Rgb::hex(0x9a6700),
                rose: Rgb::hex(0xbe123c),
                cap: (Rgb::hex(0x000000), 0.08),
                cap_text: Rgb::hex(0x44403c),
            },
        }
    }
}

// ---- the caption ---------------------------------------------------------------

/// The caption's font (Geist) size, and its key caps'.
pub const FONT: f64 = 14.0;
pub const CAP_FONT: f64 = 12.0;
/// The pill's height (fully rounded), the widest it gets, its inner padding.
pub const H: f64 = 38.0;
pub const MAX_W: f64 = 760.0;
pub const MIN_W: f64 = 96.0;
pub const PAD: f64 = 16.0;
/// Between a glyph, a text and a key cap.
pub const GAP: f64 = 10.0;
/// Gap above the pill (below the menu bar on macOS).
pub const TOP: f64 = 14.0;
/// Key caps: height, inner padding, corner radius.
pub const CAP_H: f64 = 22.0;
pub const CAP_PAD: f64 = 7.0;
pub const CAP_R: f64 = 5.0;
/// The glyphs' box height.
pub const GLYPH_H: f64 = 14.0;

/// What the caption is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionKind {
    /// Still hearing: the mic glyph, the newest word dim (empty: "Listening…").
    Partial,
    /// The sentence as heard.
    Heard,
    /// Heard and being carried out: three dots, mint.
    Working,
    /// A question from Wingsuit: amber.
    Asking,
    /// A risky click waits for a yes: amber, "say yes", Esc.
    Confirm,
    /// How to stop the agent while it clicks: Esc, "or move the mouse to stop".
    StopHint,
    /// Done: a check and what happened.
    Done,
    /// It couldn't: rose.
    Failed,
    /// Stopped by the user: grey.
    Stopped,
}

impl CaptionKind {
    pub const ALL: [CaptionKind; 9] = [
        CaptionKind::Partial,
        CaptionKind::Heard,
        CaptionKind::Working,
        CaptionKind::Asking,
        CaptionKind::Confirm,
        CaptionKind::StopHint,
        CaptionKind::Done,
        CaptionKind::Failed,
        CaptionKind::Stopped,
    ];

    /// Its name in the macOS overlay host's commands.
    pub fn word(self) -> &'static str {
        match self {
            CaptionKind::Partial => "partial",
            CaptionKind::Heard => "heard",
            CaptionKind::Working => "working",
            CaptionKind::Asking => "asking",
            CaptionKind::Confirm => "confirm",
            CaptionKind::StopHint => "stop-hint",
            CaptionKind::Done => "done",
            CaptionKind::Failed => "failed",
            CaptionKind::Stopped => "stopped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.word() == s)
    }

    /// Animated (the mic glyph or the dots move).
    pub fn animated(self) -> bool {
        matches!(self, CaptionKind::Partial | CaptionKind::Working)
    }
}

/// A small drawing in front of the text, in its colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    /// Four bars moving with the voice.
    Mic(Rgb),
    /// Four short bars: listening, nothing heard yet.
    MicIdle(Rgb),
    /// Three dots lighting up one after another.
    Dots(Rgb),
    /// A round dot.
    Dot(Rgb),
    /// A check mark.
    Check(Rgb),
}

impl Glyph {
    /// Width in points (the height is `GLYPH_H`).
    pub fn width(self) -> f64 {
        match self {
            Glyph::Mic(_) | Glyph::MicIdle(_) => 16.0,
            Glyph::Dots(_) => 17.0,
            Glyph::Dot(_) => 7.0,
            Glyph::Check(_) => 12.0,
        }
    }
}

/// One thing in the pill.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Glyph(Glyph),
    /// Text in the caption's font.
    Text(String, Rgb),
    /// A key cap.
    Cap(&'static str),
}

/// An item and where it goes: `x` from the pill's left edge, `w` wide,
/// centred vertically.
#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub x: f64,
    pub w: f64,
    pub item: Item,
}

/// The pill: its width and what's in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub w: f64,
    pub items: Vec<Placed>,
}

/// Lay out the caption in `theme`'s colours. `measure` is the width of a
/// text in the caption's font; long text keeps its end, with "…" in front.
pub fn layout(kind: CaptionKind, text: &str, theme: Theme, measure: &dyn Fn(&str) -> f64) -> Layout {
    let c = theme.colors();
    let text = text.trim();
    let or = |default: &str| if text.is_empty() { default.to_string() } else { text.to_string() };
    // (gap before, item); the main text (None: none) gets what room is left.
    let mut parts: Vec<(f64, Item)> = Vec::new();
    let mut main: Option<usize> = None;
    let mut push_main = |parts: &mut Vec<(f64, Item)>, t: String, c: Rgb| {
        main = Some(parts.len());
        parts.push((GAP, Item::Text(t, c)));
    };
    match kind {
        CaptionKind::Partial if text.is_empty() => {
            parts.push((0.0, Item::Glyph(Glyph::MicIdle(c.dim))));
            parts.push((GAP, Item::Text("Listening…".into(), c.dim)));
        }
        CaptionKind::Partial => {
            parts.push((0.0, Item::Glyph(Glyph::Mic(c.mint))));
            push_main(&mut parts, text.to_string(), c.text);
        }
        CaptionKind::Heard => push_main(&mut parts, or("…"), c.text),
        CaptionKind::Working => {
            parts.push((0.0, Item::Glyph(Glyph::Dots(c.mint))));
            push_main(&mut parts, or("Working…"), c.mint);
        }
        CaptionKind::Asking => {
            parts.push((0.0, Item::Glyph(Glyph::Dot(c.amber))));
            push_main(&mut parts, or("…"), c.amber);
        }
        CaptionKind::Confirm => {
            parts.push((0.0, Item::Glyph(Glyph::Dot(c.amber))));
            push_main(&mut parts, or("Go ahead?"), c.amber);
            parts.push((GAP, Item::Text("say yes".into(), c.dim)));
            parts.push((GAP, Item::Cap("Esc")));
        }
        CaptionKind::StopHint => {
            parts.push((0.0, Item::Cap("Esc")));
            push_main(&mut parts, or("or move the mouse to stop"), c.grey);
        }
        CaptionKind::Done => {
            parts.push((0.0, Item::Glyph(Glyph::Check(c.mint))));
            push_main(&mut parts, or("Done"), c.text);
        }
        CaptionKind::Failed => push_main(&mut parts, or("Couldn't do that"), c.rose),
        CaptionKind::Stopped => push_main(&mut parts, or("Stopped"), c.grey),
    }
    parts[0].0 = 0.0;
    let width = |item: &Item| match item {
        Item::Glyph(g) => g.width(),
        Item::Text(t, _) => measure(t),
        Item::Cap(l) => cap_width(l, measure),
    };
    // Fit the main text into what the rest leaves.
    if let Some(m) = main {
        let others: f64 = parts.iter().enumerate().map(|(i, (gap, it))| gap + if i == m { 0.0 } else { width(it) }).sum();
        let room = MAX_W - 2.0 * PAD - others;
        if let (_, Item::Text(t, _)) = &mut parts[m] {
            *t = fit(t, room, measure);
        }
        // Hearing: the newest word is dim (it may still change).
        if kind == CaptionKind::Partial
            && let (_, Item::Text(t, color)) = parts[m].clone()
            && let Some(i) = t.trim_end().rfind(' ')
        {
            parts[m] = (GAP, Item::Text(t[..=i].to_string(), color));
            parts.insert(m + 1, (0.0, Item::Text(t[i + 1..].to_string(), c.dim)));
        }
    }
    let mut x = PAD;
    let mut items = Vec::new();
    for (gap, item) in parts {
        x += gap;
        let w = width(&item);
        items.push(Placed { x, w, item });
        x += w;
    }
    Layout { w: (x + PAD).clamp(MIN_W, MAX_W).round(), items }
}

/// A key cap's width for `label`.
pub fn cap_width(label: &str, measure: &dyn Fn(&str) -> f64) -> f64 {
    (measure(label) * CAP_FONT / FONT + 2.0 * CAP_PAD).round()
}

/// The text that fits in `max`: the end of it, with "…" in front.
pub fn fit(text: &str, max: f64, measure: &dyn Fn(&str) -> f64) -> String {
    if measure(text) <= max {
        return text.to_string();
    }
    let words: Vec<&str> = text.split(' ').collect();
    for start in 1..words.len() {
        let s = format!("…{}", words[start..].join(" "));
        if measure(&s) <= max {
            return s;
        }
    }
    // One huge word: its last characters.
    let chars: Vec<char> = text.chars().collect();
    for start in 1..chars.len() {
        let s = format!("…{}", chars[start..].iter().collect::<String>());
        if measure(&s) <= max {
            return s;
        }
    }
    String::new()
}

// ---- painting -------------------------------------------------------------------

/// `c` at opacity `a`, premultiplied B G R A.
pub fn bgra(c: Rgb, a: f32) -> u32 {
    let a = a.clamp(0.0, 1.0);
    let a8 = (a * 255.0).round() as u32;
    let p = |v: u8| (v as f32 * a).round() as u32;
    (a8 << 24) | (p(c.0) << 16) | (p(c.1) << 8) | p(c.2)
}

/// `src` over `dst`, both premultiplied.
pub fn over(dst: u32, src: u32) -> u32 {
    let sa = src >> 24;
    if sa == 255 {
        return src;
    }
    if sa == 0 {
        return dst;
    }
    let k = 255 - sa;
    let ch = |sh: u32| (((src >> sh) & 0xFF) + (((dst >> sh) & 0xFF) * k + 127) / 255).min(255) << sh;
    ch(24) | ch(16) | ch(8) | ch(0)
}

/// Distance from `p` to the segment `a`-`b`.
fn seg_dist(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / (dx * dx + dy * dy).max(1e-6)).clamp(0.0, 1.0);
    ((p.0 - a.0 - t * dx).powi(2) + (p.1 - a.1 - t * dy).powi(2)).sqrt()
}

/// A rounded bar centred at (`cx`, `cy`), `w` wide and `h` tall: its
/// signed distance.
fn bar_sd(p: (f32, f32), cx: f32, cy: f32, w: f32, h: f32) -> f32 {
    let r = w / 2.0;
    let half = (h / 2.0 - r).max(0.0);
    seg_dist(p, (cx, cy - half), (cx, cy + half)) - r
}

/// A glyph at time `t` (seconds), `scale` pixels per point: (width,
/// height, pixels).
pub fn paint_glyph(g: Glyph, t: f32, scale: f32) -> (usize, usize, Vec<u32>) {
    let (w, h) = ((g.width() as f32 * scale).ceil() as usize, (GLYPH_H as f32 * scale).ceil() as usize);
    let mut px = vec![0u32; w * h];
    let mid = GLYPH_H as f32 / 2.0;
    // Signed distance (points) and colour at a point (points).
    let shape = |p: (f32, f32)| -> (f32, Rgb, f32) {
        match g {
            Glyph::Mic(c) | Glyph::MicIdle(c) => {
                let idle = matches!(g, Glyph::MicIdle(_));
                let base = [4.0f32, 10.0, 6.0, 2.0];
                let mut best = (f32::MAX, c, 1.0);
                for (i, b) in base.iter().enumerate() {
                    let cx = 2.0 + 4.0 * i as f32;
                    let h = if idle {
                        4.0
                    } else {
                        let swing = 0.5 + 0.5 * (t * 7.0 + i as f32 * 1.7).sin() * (t * 3.1 + i as f32).cos();
                        (b * (0.55 + 0.75 * swing)).clamp(2.0, 13.0)
                    };
                    let d = bar_sd(p, cx, mid, 2.0, h);
                    if d < best.0 {
                        best = (d, c, 1.0);
                    }
                }
                best
            }
            Glyph::Dots(c) => {
                let mut best = (f32::MAX, c, 1.0);
                for i in 0..3 {
                    let cx = 1.75 + 6.75 * i as f32;
                    let d = ((p.0 - cx).powi(2) + (p.1 - mid).powi(2)).sqrt() - 1.75;
                    if d < best.0 {
                        // A light running left to right.
                        let phase = (t * 1.6 - i as f32 * 0.22).rem_euclid(1.0);
                        let a = 0.3 + 0.7 * (1.0 - (phase * 2.0 - 0.3).abs().min(1.0));
                        best = (d, c, a);
                    }
                }
                best
            }
            Glyph::Dot(c) => (((p.0 - 3.5).powi(2) + (p.1 - mid).powi(2)).sqrt() - 3.5, c, 1.0),
            Glyph::Check(c) => {
                let (a, b, e) = ((1.2, mid + 0.2), (4.4, mid + 3.4), (10.8, mid - 3.4));
                (seg_dist(p, a, b).min(seg_dist(p, b, e)) - 0.95, c, 1.0)
            }
        }
    };
    for y in 0..h {
        for x in 0..w {
            let p = ((x as f32 + 0.5) / scale, (y as f32 + 0.5) / scale);
            let (d, c, a) = shape(p);
            let cov = (0.5 - d * scale).clamp(0.0, 1.0);
            if cov > 0.0 {
                px[y * w + x] = bgra(c, cov * a);
            }
        }
    }
    (w, h, px)
}

/// Development: `WINGSUIT_CAPTION_THEME=light` (or `dark`) shows the
/// caption in that theme whatever the system's is.
pub fn theme_override() -> Option<Theme> {
    match std::env::var("WINGSUIT_CAPTION_THEME").ok()?.trim() {
        "light" => Some(Theme::Light),
        "dark" => Some(Theme::Dark),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 8 points per character.
    fn mono(s: &str) -> f64 {
        s.chars().count() as f64 * 8.0
    }

    fn texts(l: &Layout) -> Vec<(String, Rgb)> {
        l.items.iter().filter_map(|p| if let Item::Text(t, c) = &p.item { Some((t.clone(), *c)) } else { None }).collect()
    }

    const D: Theme = Theme::Dark;

    #[test]
    fn kinds_round_trip() {
        for k in CaptionKind::ALL {
            assert_eq!(CaptionKind::parse(k.word()), Some(k));
        }
        assert_eq!(CaptionKind::parse("loud"), None);
    }

    #[test]
    fn hearing_dims_the_newest_word() {
        let c = D.colors();
        let l = layout(CaptionKind::Partial, "open my last invoice and send", D, &mono);
        assert_eq!(l.items[0].item, Item::Glyph(Glyph::Mic(c.mint)));
        assert_eq!(texts(&l), vec![("open my last invoice and ".into(), c.text), ("send".into(), c.dim)]);
        // The dim word follows straight on.
        let (a, b) = (&l.items[1], &l.items[2]);
        assert_eq!(a.x + a.w, b.x);
        assert_eq!(l.w, (b.x + b.w + PAD).round());
        // Nothing yet: the idle glyph and "Listening…", dim.
        let l = layout(CaptionKind::Partial, "  ", D, &mono);
        assert_eq!(l.items[0].item, Item::Glyph(Glyph::MicIdle(c.dim)));
        assert_eq!(texts(&l), vec![("Listening…".into(), c.dim)]);
    }

    #[test]
    fn each_state_has_its_parts() {
        let c = D.colors();
        let l = layout(CaptionKind::Working, "Opening Mail…", D, &mono);
        assert_eq!(l.items[0].item, Item::Glyph(Glyph::Dots(c.mint)));
        assert_eq!(texts(&l), vec![("Opening Mail…".into(), c.mint)]);
        assert_eq!(l.items[1].x, PAD + 17.0 + GAP);
        let l = layout(CaptionKind::Confirm, "Send this email to Marco?", D, &mono);
        assert_eq!(texts(&l), vec![("Send this email to Marco?".into(), c.amber), ("say yes".into(), c.dim)]);
        assert_eq!(l.items.last().unwrap().item, Item::Cap("Esc"));
        let l = layout(CaptionKind::StopHint, "", D, &mono);
        assert_eq!(l.items[0], Placed { x: PAD, w: cap_width("Esc", &mono), item: Item::Cap("Esc") });
        assert_eq!(texts(&l), vec![("or move the mouse to stop".into(), c.grey)]);
        assert_eq!(layout(CaptionKind::Done, "Sent", D, &mono).items[0].item, Item::Glyph(Glyph::Check(c.mint)));
        assert_eq!(texts(&layout(CaptionKind::Failed, "Couldn't find the Send button", D, &mono))[0].1, c.rose);
        assert_eq!(texts(&layout(CaptionKind::Stopped, "", D, &mono)), vec![("Stopped".into(), c.grey)]);
        // The light theme's text is dark.
        let light = layout(CaptionKind::Heard, "hi", Theme::Light, &mono);
        assert_eq!(texts(&light)[0].1, Theme::Light.colors().text);
    }

    #[test]
    fn long_text_keeps_its_end_and_the_rest_stays() {
        let long = "word ".repeat(40) + "the end";
        let l = layout(CaptionKind::Heard, &long, D, &mono);
        let t = &texts(&l)[0].0;
        assert!(t.starts_with('…') && t.ends_with("the end"), "{t}");
        assert!(l.w <= MAX_W);
        let l = layout(CaptionKind::Confirm, &long, D, &mono);
        assert!(l.w <= MAX_W);
        assert_eq!(l.items.last().unwrap().item, Item::Cap("Esc"));
    }

    #[test]
    fn glyphs_paint() {
        let ink = |px: &[u32]| px.iter().filter(|p| *p >> 24 > 128).count();
        let m = Rgb::hex(0x9ee6c9);
        for g in [Glyph::Mic(m), Glyph::MicIdle(m), Glyph::Dots(m), Glyph::Dot(m), Glyph::Check(m)] {
            let (w, h, px) = paint_glyph(g, 0.3, 2.0);
            assert_eq!((w, h), ((g.width() * 2.0) as usize, 28));
            assert!(ink(&px) > 20, "{g:?}");
        }
    }
}
