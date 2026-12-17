//! The live caption: a small pill at the top centre of the screen showing
//! what Wingsuit hears while you talk (partials, then the final sentence),
//! a question it asks, and nothing otherwise.
//!
//! Same look as the Windows caption (`wingsuit-windows/src/caption.rs`; keep
//! them in step): sizes are Windows' pixels at 96 DPI taken as points. It sits
//! just below the menu bar. Drawn by the overlay host process (see
//! [`crate::overlay`]), whose windows are click-through and excluded from
//! screen capture, so the vision brain's screenshots never contain it.

use std::time::{Duration, Instant};

use anyhow::Result;

/// What the caption is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionKind {
    /// Still hearing: the text may change (dimmer, the dot shimmers).
    Partial,
    /// The sentence as heard (white).
    Heard,
    /// Heard and being carried out (white, the dot shimmers).
    Working,
    /// A question from Wingsuit (warm).
    Asking,
}

impl CaptionKind {
    pub(crate) fn word(self) -> &'static str {
        match self {
            CaptionKind::Partial => "partial",
            CaptionKind::Heard => "heard",
            CaptionKind::Working => "working",
            CaptionKind::Asking => "asking",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "partial" => CaptionKind::Partial,
            "heard" => CaptionKind::Heard,
            "working" => CaptionKind::Working,
            "asking" => CaptionKind::Asking,
            _ => return None,
        })
    }
}

/// Handle to the caption (drawn by the overlay host). Dropping it hides it.
pub struct Caption;

impl Caption {
    pub fn start() -> Result<Self> {
        crate::overlay::host_send("caption-hide 0")?;
        Ok(Caption)
    }

    pub fn show(&self, text: &str, kind: CaptionKind) {
        // One command per line: the text can't carry line breaks.
        let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        let _ = crate::overlay::host_send(&format!("caption {} {}", kind.word(), text.trim()));
    }

    /// Fade out after `delay` (cancelled by the next [`Caption::show`]).
    pub fn hide_after(&self, delay: Duration) {
        let _ = crate::overlay::host_send(&format!("caption-hide {}", delay.as_millis()));
    }
}

impl Drop for Caption {
    fn drop(&mut self) {
        let _ = crate::overlay::host_send("caption-hide 0");
    }
}

/// The glow's palette, for the dot.
const PALETTE: [(f64, f64, f64); 6] =
    [(139.0, 92.0, 246.0), (59.0, 130.0, 246.0), (34.0, 211.0, 238.0), (52.0, 211.0, 153.0), (251.0, 146.0, 60.0), (236.0, 72.0, 153.0)];

fn palette(h: f64) -> (f64, f64, f64) {
    let h = h.rem_euclid(1.0) * PALETTE.len() as f64;
    let i = h.floor() as usize % PALETTE.len();
    let j = (i + 1) % PALETTE.len();
    let t = h - h.floor();
    let t = t * t * (3.0 - 2.0 * t);
    let (a, b) = (PALETTE[i], PALETTE[j]);
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, a.2 + (b.2 - a.2) * t)
}

// Windows' sizes (px at 96 DPI) as points.
/// Widest pill and its height.
const MAX_W: f64 = 760.0;
const H: f64 = 44.0;
const MIN_W: f64 = 120.0;
const PAD: f64 = 16.0;
const DOT_R: f64 = 3.5;
const GAP: f64 = 10.0;
/// Gap above the pill (below the menu bar here).
const TOP: f64 = 14.0;
const FONT_SIZE: f64 = 15.0;

/// What's shown, after placeholder and fitting: (line, width of the pill).
fn layout(text: &str, measure: &dyn Fn(&str) -> f64) -> (String, f64) {
    let max_text = MAX_W - 2.0 * PAD - 2.0 * DOT_R - GAP;
    let shown = if text.trim().is_empty() { "Listening…".to_string() } else { text.trim().to_string() };
    let line = fit(&shown, max_text, measure);
    let w = (2.0 * PAD + 2.0 * DOT_R + GAP + measure(&line)).clamp(MIN_W, MAX_W);
    (line, w)
}

/// The text that fits in `max` points: the end of it, with "…" in front.
fn fit(text: &str, max: f64, measure: &dyn Fn(&str) -> f64) -> String {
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

pub(crate) use view::CaptionView;

mod view {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSFont, NSFontAttributeName, NSFontWeightMedium, NSStringDrawing};
    use objc2_core_foundation::{CFType, CGPoint, CGRect, CGSize};
    use objc2_core_graphics::CGColor;
    use objc2_foundation::{NSDictionary, NSString};
    use objc2_quartz_core::{CALayer, CATextLayer};

    use super::*;

    /// The caption's layers in the overlay host (main thread only).
    pub(crate) struct CaptionView {
        pill: Retained<CALayer>,
        dot: Retained<CALayer>,
        label: Retained<CATextLayer>,
        font: Retained<NSFont>,
        attrs: Retained<NSDictionary<NSString, AnyObject>>,
        /// Where the pill's top edge goes, in the screen layer (bottom-left origin).
        top_y: f64,
        screen_w: f64,
        text: String,
        kind: CaptionKind,
        laid_out: Option<(String, CaptionKind)>,
        visible: bool,
        alpha: f32,
        hide_at: Option<Instant>,
    }

    impl CaptionView {
        /// `frame` and `visible` are the screen's frame and visible frame
        /// (AppKit coordinates); `root` is its overlay layer.
        pub fn new(root: &CALayer, frame: CGRect, visible: CGRect, scale: f64) -> Self {
            let pill = CALayer::new();
            pill.setContentsScale(scale);
            pill.setOpacity(0.0);
            pill.setBackgroundColor(Some(&CGColor::new_srgb(11.0 / 255.0, 11.0 / 255.0, 13.0 / 255.0, 0.92)));
            pill.setCornerRadius(H / 2.0);
            root.addSublayer(&pill);
            let dot = CALayer::new();
            dot.setContentsScale(scale);
            dot.setCornerRadius(DOT_R);
            dot.setFrame(CGRect { origin: CGPoint { x: PAD, y: H / 2.0 - DOT_R }, size: CGSize { width: 2.0 * DOT_R, height: 2.0 * DOT_R } });
            pill.addSublayer(&dot);
            let label = CATextLayer::new();
            label.setContentsScale(scale);
            let font = NSFont::systemFontOfSize_weight(FONT_SIZE, unsafe { NSFontWeightMedium });
            unsafe { label.setFont(Some(&*(Retained::as_ptr(&font) as *const CFType))) };
            label.setFontSize(FONT_SIZE);
            pill.addSublayer(&label);
            let key: &NSString = unsafe { NSFontAttributeName };
            let obj: &AnyObject = &font;
            let attrs = NSDictionary::from_slices(&[key], &[obj]);
            // The menu bar (and notch) are above the visible frame.
            let menu_bar = (frame.origin.y + frame.size.height) - (visible.origin.y + visible.size.height);
            let top_y = frame.size.height - menu_bar.max(0.0) - TOP;
            Self {
                pill,
                dot,
                label,
                font,
                attrs,
                top_y,
                screen_w: frame.size.width,
                text: String::new(),
                kind: CaptionKind::Partial,
                laid_out: None,
                visible: false,
                alpha: 0.0,
                hide_at: None,
            }
        }

        pub fn show(&mut self, text: String, kind: CaptionKind) {
            self.text = text;
            self.kind = kind;
            self.visible = true;
            self.hide_at = None;
        }

        pub fn hide_after(&mut self, delay: Duration, now: Instant) {
            self.hide_at = Some(now + delay);
        }

        fn measure(&self, s: &str) -> CGSize {
            unsafe { NSString::from_str(s).sizeWithAttributes(Some(&self.attrs)) }
        }

        /// One frame: fade, and lay out again when the text changed.
        pub fn tick(&mut self, dt: f32, t: f32, now: Instant) {
            if self.hide_at.is_some_and(|h| now >= h) {
                self.visible = false;
                self.hide_at = None;
            }
            let target = if self.visible { 1.0 } else { 0.0 };
            self.alpha += (target - self.alpha) * (1.0 - (-dt * 14.0).exp());
            if (target - self.alpha).abs() < 0.01 {
                self.alpha = target;
            }
            self.pill.setOpacity(self.alpha);
            if self.alpha <= 0.0 {
                return;
            }
            let placeholder = self.text.trim().is_empty();
            if self.laid_out.as_ref() != Some(&(self.text.clone(), self.kind)) {
                let (line, w) = layout(&self.text, &|s| self.measure(s).width);
                let th = self.measure(if line.is_empty() { " " } else { &line }).height.ceil();
                self.pill.setFrame(CGRect {
                    origin: CGPoint { x: ((self.screen_w - w) / 2.0).round(), y: self.top_y - H },
                    size: CGSize { width: w, height: H },
                });
                let tx = PAD + 2.0 * DOT_R + GAP;
                self.label.setFrame(CGRect {
                    origin: CGPoint { x: tx, y: ((H - th) / 2.0).round() },
                    size: CGSize { width: (w - tx - PAD + 4.0).max(0.0), height: th },
                });
                let ns = NSString::from_str(&line);
                unsafe { self.label.setString(Some(&ns)) };
                let text_alpha = match (self.kind, placeholder) {
                    (_, true) => 0.45,
                    (CaptionKind::Partial, _) => 0.72,
                    _ => 1.0,
                };
                let (r, g, b) = if self.kind == CaptionKind::Asking { (253.0, 230.0, 138.0) } else { (250.0, 250.0, 250.0) };
                self.label.setForegroundColor(Some(&CGColor::new_srgb(r / 255.0, g / 255.0, b / 255.0, text_alpha)));
                self.laid_out = Some((self.text.clone(), self.kind));
            }
            let (r, g, b) = match self.kind {
                CaptionKind::Heard => (250.0, 250.0, 250.0),
                CaptionKind::Asking => (253.0, 230.0, 138.0),
                _ => palette(t as f64 * 0.35),
            };
            self.dot.setBackgroundColor(Some(&CGColor::new_srgb(r / 255.0, g / 255.0, b / 255.0, 1.0)));
            let _ = &self.font;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 8 points per character.
    fn mono(s: &str) -> f64 {
        s.chars().count() as f64 * 8.0
    }

    #[test]
    fn kinds_round_trip() {
        for k in [CaptionKind::Partial, CaptionKind::Heard, CaptionKind::Working, CaptionKind::Asking] {
            assert_eq!(CaptionKind::parse(k.word()), Some(k));
        }
    }

    #[test]
    fn short_text_fits_and_empty_says_listening() {
        let (line, w) = layout("open safari", &mono);
        assert_eq!(line, "open safari");
        assert_eq!(w, 2.0 * PAD + 2.0 * DOT_R + GAP + 88.0);
        let (line, w) = layout("  ", &mono);
        assert_eq!(line, "Listening…");
        assert!(w >= MIN_W);
    }

    #[test]
    fn long_text_keeps_its_end() {
        let long = "word ".repeat(40) + "the end";
        let (line, w) = layout(&long, &mono);
        assert!(line.starts_with('…') && line.ends_with("the end"));
        assert!(w <= MAX_W);
    }
}
