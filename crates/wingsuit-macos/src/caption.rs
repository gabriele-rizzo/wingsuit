//! The live caption: a pill at the top centre of the screen showing what
//! Wingsuit hears while you talk, what it's doing, a question or a
//! confirmation it waits for, how to stop it, and how it ended.
//!
//! Its states, layout and colours are `wingsuit_core::look`'s, shared with
//! Windows (`wingsuit-windows/src/caption.rs`); text is Geist, bundled
//! (`assets/fonts`). Its background is the system's blur under a light or
//! dark tint, following the system's appearance. It sits just below the
//! menu bar. Drawn by the overlay
//! host process (see [`crate::overlay`]), whose windows are click-through and
//! excluded from screen capture, so the vision brain's screenshots never
//! contain it.

use std::time::{Duration, Instant};

use anyhow::Result;

pub use wingsuit_core::look::CaptionKind;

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

pub(crate) use view::CaptionView;

mod view {
    use std::ffi::c_void;

    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSFont, NSFontAttributeName, NSFontWeightRegular,
        NSStringDrawing, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    };
    use objc2_core_foundation::{CFData, CFType, CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{CGColor, CGDataProvider, CGImage};
    use objc2_foundation::{NSDictionary, NSString};
    use objc2_quartz_core::{CALayer, CATextLayer};
    use wingsuit_core::look::{self, Item, Layout, Rgb, Theme};

    use super::*;

    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        fn CTFontManagerRegisterGraphicsFont(font: *const c_void, error: *mut *const c_void) -> bool;
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGFontCreateWithDataProvider(provider: *const c_void) -> *const c_void;
    }

    const GEIST: &[u8] = include_bytes!("../../../assets/fonts/Geist-Regular.ttf");

    /// Geist at `size` (registered with this process once), else the
    /// system's font.
    fn ui_font(size: f64) -> Retained<NSFont> {
        static REGISTERED: std::sync::Once = std::sync::Once::new();
        REGISTERED.call_once(|| {
            let data = CFData::from_bytes(GEIST);
            if let Some(provider) = CGDataProvider::with_cf_data(Some(&data)) {
                unsafe {
                    let font = CGFontCreateWithDataProvider((&*provider as *const CGDataProvider).cast());
                    if !font.is_null() {
                        CTFontManagerRegisterGraphicsFont(font, std::ptr::null_mut());
                    }
                }
            }
        });
        NSFont::fontWithName_size(&NSString::from_str("Geist-Regular"), size).unwrap_or_else(|| NSFont::systemFontOfSize_weight(size, unsafe { NSFontWeightRegular }))
    }

    fn color(c: Rgb, a: f64) -> objc2_core_foundation::CFRetained<CGColor> {
        let (r, g, b) = c.f32();
        CGColor::new_srgb(r as f64, g as f64, b as f64, a)
    }

    /// The system's appearance.
    fn theme() -> Theme {
        if let Some(t) = look::theme_override() {
            return t;
        }
        if crate::permissions::dark_mode() { Theme::Dark } else { Theme::Light }
    }

    /// A font and the attributes that measure text in it.
    struct Font {
        font: Retained<NSFont>,
        attrs: Retained<NSDictionary<NSString, AnyObject>>,
    }

    impl Font {
        fn new(size: f64) -> Self {
            let font = ui_font(size);
            let key: &NSString = unsafe { NSFontAttributeName };
            let obj: &AnyObject = &font;
            let attrs = NSDictionary::from_slices(&[key], &[obj]);
            Self { font, attrs }
        }

        fn size(&self, s: &str) -> CGSize {
            unsafe { NSString::from_str(if s.is_empty() { " " } else { s }).sizeWithAttributes(Some(&self.attrs)) }
        }

        fn text_layer(&self, parent: &CALayer, scale: f64) -> Retained<CATextLayer> {
            let l = CATextLayer::new();
            l.setContentsScale(scale);
            unsafe { l.setFont(Some(&*(Retained::as_ptr(&self.font) as *const CFType))) };
            l.setFontSize(self.font.pointSize());
            parent.addSublayer(&l);
            l
        }
    }

    /// A key cap: its box and its label.
    struct CapLayer {
        cap: Retained<CALayer>,
        label: Retained<CATextLayer>,
    }

    /// The caption in the overlay host (main thread only): the system's blur
    /// with the pill's tint and content in a view above it.
    pub(crate) struct CaptionView {
        blur: Retained<NSVisualEffectView>,
        holder: Retained<NSView>,
        /// The holder's layer: the tint, and the glyph, texts and caps on it.
        pill: Retained<CALayer>,
        glyph: Retained<CALayer>,
        texts: Vec<Retained<CATextLayer>>,
        caps: Vec<CapLayer>,
        font: Font,
        cap_font: Font,
        scale: f64,
        /// Where the pill's top edge goes, in the screen's view (bottom-left origin).
        top_y: f64,
        screen_w: f64,
        text: String,
        kind: CaptionKind,
        theme: Theme,
        theme_checked: Option<Instant>,
        /// The layout shown, and what it was made from.
        laid_out: Option<(String, CaptionKind, Theme, Layout)>,
        visible: bool,
        alpha: f32,
        hide_at: Option<Instant>,
    }

    impl CaptionView {
        /// `frame` and `visible` are the screen's frame and visible frame
        /// (AppKit coordinates); `content` is its overlay window's view.
        pub fn new(mtm: MainThreadMarker, content: &NSView, frame: CGRect, visible: CGRect, scale: f64) -> Self {
            let zero = CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: 0.0, height: 0.0 } };
            let blur = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), zero);
            blur.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
            blur.setState(NSVisualEffectState::Active);
            blur.setWantsLayer(true);
            if let Some(l) = blur.layer() {
                l.setCornerRadius(look::H / 2.0);
                l.setMasksToBounds(true);
            }
            blur.setAlphaValue(0.0);
            content.addSubview(&blur);
            let holder = NSView::initWithFrame(NSView::alloc(mtm), zero);
            holder.setWantsLayer(true);
            holder.setAlphaValue(0.0);
            content.addSubview(&holder);
            let pill = holder.layer().unwrap_or_default();
            pill.setContentsScale(scale);
            pill.setCornerRadius(look::H / 2.0);
            let glyph = CALayer::new();
            glyph.setContentsScale(scale);
            pill.addSublayer(&glyph);
            let font = Font::new(look::FONT);
            let cap_font = Font::new(look::CAP_FONT);
            let texts = (0..3).map(|_| font.text_layer(&pill, scale)).collect();
            let caps = (0..2)
                .map(|_| {
                    let cap = CALayer::new();
                    cap.setContentsScale(scale);
                    cap.setCornerRadius(look::CAP_R);
                    pill.addSublayer(&cap);
                    let label = cap_font.text_layer(&cap, scale);
                    CapLayer { cap, label }
                })
                .collect();
            // The menu bar (and notch) are above the visible frame.
            let menu_bar = (frame.origin.y + frame.size.height) - (visible.origin.y + visible.size.height);
            let top_y = frame.size.height - menu_bar.max(0.0) - look::TOP;
            Self {
                blur,
                holder,
                pill,
                glyph,
                texts,
                caps,
                font,
                cap_font,
                scale,
                top_y,
                screen_w: frame.size.width,
                text: String::new(),
                kind: CaptionKind::Partial,
                theme: theme(),
                theme_checked: None,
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

        /// One frame: fade, lay out again when the text or the theme changed,
        /// animate the glyph.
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
            self.blur.setAlphaValue(self.alpha as f64);
            self.holder.setAlphaValue(self.alpha as f64);
            if self.alpha <= 0.0 {
                return;
            }
            if self.theme_checked.is_none_or(|c| now.duration_since(c) > Duration::from_secs(1)) {
                self.theme = theme();
                self.theme_checked = Some(now);
            }
            let fresh = self.laid_out.as_ref().is_none_or(|(t, k, th, _)| *t != self.text || *k != self.kind || *th != self.theme);
            if fresh {
                let layout = look::layout(self.kind, &self.text, self.theme, &|s| self.font.size(s).width);
                self.place(&layout);
                self.laid_out = Some((self.text.clone(), self.kind, self.theme, layout));
            }
            // The glyph: drawn again while it moves.
            let glyph = self.laid_out.as_ref().and_then(|(_, _, _, l)| l.items.iter().find_map(|p| if let Item::Glyph(g) = p.item { Some((g, p.x)) } else { None }));
            match glyph {
                Some((g, x)) if fresh || self.kind.animated() => {
                    let (w, h, px) = look::paint_glyph(g, t, self.scale as f32);
                    if let Some(img) = crate::overlay::image(&px, w as i32, h as i32) {
                        unsafe { self.glyph.setContents(Some(&*(&*img as *const CGImage as *const AnyObject))) };
                    }
                    let (gw, gh) = (w as f64 / self.scale, h as f64 / self.scale);
                    self.glyph.setFrame(CGRect { origin: CGPoint { x, y: ((look::H - gh) / 2.0).round() }, size: CGSize { width: gw, height: gh } });
                    self.glyph.setOpacity(1.0);
                }
                Some(_) => {}
                None => self.glyph.setOpacity(0.0),
            }
        }

        /// Size the pill, tint it for the theme, put its texts and key caps in place.
        fn place(&self, layout: &Layout) {
            let (w, h) = (layout.w, look::H);
            let frame = CGRect { origin: CGPoint { x: ((self.screen_w - w) / 2.0).round(), y: self.top_y - h }, size: CGSize { width: w, height: h } };
            self.blur.setFrame(frame);
            self.holder.setFrame(frame);
            let (name, material) = match self.theme {
                Theme::Dark => (unsafe { NSAppearanceNameDarkAqua }, NSVisualEffectMaterial::HUDWindow),
                Theme::Light => (unsafe { NSAppearanceNameAqua }, NSVisualEffectMaterial::Popover),
            };
            self.blur.setAppearance(NSAppearance::appearanceNamed(name).as_deref());
            self.blur.setMaterial(material);
            let colors = self.theme.colors();
            self.pill.setBackgroundColor(Some(&color(colors.tint.0, colors.tint.1 as f64)));
            let (mut ti, mut ci) = (0, 0);
            for p in &layout.items {
                match &p.item {
                    Item::Text(text, c) if ti < self.texts.len() => {
                        let l = &self.texts[ti];
                        let th = self.font.size(text).height.ceil();
                        l.setFrame(CGRect { origin: CGPoint { x: p.x, y: ((h - th) / 2.0).round() }, size: CGSize { width: p.w + 4.0, height: th } });
                        unsafe { l.setString(Some(&NSString::from_str(text))) };
                        l.setForegroundColor(Some(&color(*c, 1.0)));
                        l.setOpacity(1.0);
                        ti += 1;
                    }
                    Item::Cap(label) if ci < self.caps.len() => {
                        let c = &self.caps[ci];
                        c.cap.setFrame(CGRect { origin: CGPoint { x: p.x, y: ((h - look::CAP_H) / 2.0).round() }, size: CGSize { width: p.w, height: look::CAP_H } });
                        c.cap.setBackgroundColor(Some(&color(colors.cap.0, colors.cap.1 as f64)));
                        let s = self.cap_font.size(label);
                        let (lw, lh) = (s.width.ceil(), s.height.ceil());
                        c.label.setFrame(CGRect { origin: CGPoint { x: ((p.w - lw) / 2.0).round(), y: ((look::CAP_H - lh) / 2.0).round() }, size: CGSize { width: lw + 2.0, height: lh } });
                        unsafe { c.label.setString(Some(&NSString::from_str(label))) };
                        c.label.setForegroundColor(Some(&color(colors.cap_text, 1.0)));
                        c.cap.setOpacity(1.0);
                        ci += 1;
                    }
                    _ => {}
                }
            }
            for l in &self.texts[ti..] {
                l.setOpacity(0.0);
            }
            for c in &self.caps[ci..] {
                c.cap.setOpacity(0.0);
            }
        }
    }
}
