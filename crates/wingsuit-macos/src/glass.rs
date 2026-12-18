//! The app window's two navigation buttons, in Liquid Glass (macOS 26+):
//! a round back button in the bottom-left corner and the next step's action
//! ("Continue" and its key) in the bottom-right one.
//!
//! They are AppKit buttons over the window's own view (the app draws
//! everything else with gpui, which can't sample what's behind it). A click
//! is left in [`take_press`] for the app to pick up; their keys (Return…)
//! are handled by the app, so the buttons never take keyboard focus.
//! Older macOS has no glass: [`Nav::attach`] returns None and the app draws
//! its own buttons, as it does on Windows.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU8, Ordering};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAccessibility, NSAppearance, NSAppearanceCustomization, NSAppearanceNameDarkAqua, NSForegroundColorAttributeName, NSBezelStyle, NSBezierPath, NSButton, NSCellImagePosition, NSColor, NSControlSize, NSFocusRingType, NSFont, NSFontAttributeName, NSFontWeightMedium,
    NSFontWeightSemibold, NSImage, NSImageSymbolConfiguration, NSStringDrawing, NSView,
};
use objc2_core_foundation::{CFData, CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGDataProvider;
use objc2_foundation::{NSAttributedString, NSDictionary, NSString};

/// How far the buttons sit from the window's edges, and how tall they are.
pub const MARGIN: f64 = 16.0;
pub const HEIGHT: f64 = 44.0;

/// Which button was clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Back,
    Next,
}

static PRESSED: AtomicU8 = AtomicU8::new(0);

/// The button clicked since the last call, if any.
pub fn take_press() -> Option<Press> {
    match PRESSED.swap(0, Ordering::SeqCst) {
        1 => Some(Press::Back),
        2 => Some(Press::Next),
        _ => None,
    }
}

/// A click is waiting for [`take_press`].
pub fn pressed() -> bool {
    PRESSED.load(Ordering::SeqCst) != 0
}

define_class!(
    /// The buttons' target: notes which one was clicked.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "WingsuitGlassNavTarget"]
    struct Target;

    impl Target {
        #[unsafe(method(press:))]
        fn press(&self, sender: &NSButton) {
            PRESSED.store(sender.tag() as u8, Ordering::SeqCst);
        }
    }
);

#[link(name = "CoreText", kind = "framework")]
unsafe extern "C" {
    fn CTFontManagerRegisterGraphicsFont(font: *const c_void, error: *mut *const c_void) -> bool;
}
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGFontCreateWithDataProvider(provider: *const c_void) -> *const c_void;
}

const GEIST_MEDIUM: &[u8] = include_bytes!("../../../assets/fonts/Geist-Medium.ttf");

/// Geist Medium at `size` (registered with this process once), else the
/// system's font.
fn label_font(size: f64) -> Retained<NSFont> {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        let data = CFData::from_bytes(GEIST_MEDIUM);
        if let Some(provider) = CGDataProvider::with_cf_data(Some(&data)) {
            unsafe {
                let font = CGFontCreateWithDataProvider((&*provider as *const CGDataProvider).cast());
                if !font.is_null() {
                    CTFontManagerRegisterGraphicsFont(font, std::ptr::null_mut());
                }
            }
        }
    });
    NSFont::fontWithName_size(&NSString::from_str("Geist-Medium"), size).unwrap_or_else(|| NSFont::systemFontOfSize_weight(size, unsafe { NSFontWeightMedium }))
}

/// A key cap: `key` in a thin rounded box, in `ink` (drawn in colour:
/// a template image greys out with the window).
fn key_cap(key: &str, ink: Retained<NSColor>) -> Retained<NSImage> {
    let font = label_font(12.0);
    let (fk, ck): (&NSString, &NSString) = unsafe { (NSFontAttributeName, NSForegroundColorAttributeName) };
    let (fo, co): (&AnyObject, &AnyObject) = (&font, &ink);
    let attrs = NSDictionary::from_slices(&[fk, ck], &[fo, co]);
    let edge = ink.colorWithAlphaComponent(ink.alphaComponent() * 0.45);
    let text = NSString::from_str(key);
    let size = unsafe { text.sizeWithAttributes(Some(&attrs)) };
    let (w, h) = ((size.width + 12.0).max(22.0).ceil(), 22.0);
    let draw = RcBlock::new(move |rect: CGRect| -> Bool {
        let bezel = CGRect::new(CGPoint::new(rect.origin.x + 0.5, rect.origin.y + 0.5), CGSize::new(rect.size.width - 1.0, rect.size.height - 1.0));
        let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bezel, 6.0, 6.0);
        edge.set();
        path.setLineWidth(1.0);
        path.stroke();
        let at = CGPoint::new(rect.origin.x + (rect.size.width - size.width) / 2.0, rect.origin.y + (rect.size.height - size.height) / 2.0);
        unsafe { text.drawAtPoint_withAttributes(at, Some(&attrs)) };
        Bool::YES
    });
    NSImage::imageWithSize_flipped_drawingHandler(CGSize::new(w, h), false, &draw)
}

/// The next button as last set: (label, key, enabled).
type NextState = (String, Option<String>, bool);
/// What `Nav::set` last showed: (left symbol, next, the view's bounds).
type Shown = (Option<String>, Option<NextState>, CGRect);

/// An SF Symbol in white (drawn in colour: a template greys out with the
/// window).
fn symbol(name: &str) -> Option<Retained<NSImage>> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), None)?;
    let white = objc2_foundation::NSArray::from_retained_slice(&[NSColor::whiteColor()]);
    let config = NSImageSymbolConfiguration::configurationWithPointSize_weight(15.0, unsafe { NSFontWeightSemibold })
        .configurationByApplyingConfiguration(&NSImageSymbolConfiguration::configurationWithPaletteColors(&white));
    Some(image.imageWithSymbolConfiguration(&config).unwrap_or(image))
}

/// The two buttons, on one window's view.
pub struct Nav {
    view: Retained<NSView>,
    back: Retained<NSButton>,
    next: Retained<NSButton>,
    _target: Retained<Target>,
    shown: RefCell<Option<Shown>>,
}

impl Nav {
    /// Puts the (hidden) buttons on `ns_view`; None where there's no glass
    /// (before macOS 26) or off the main thread.
    ///
    /// # Safety
    /// `ns_view` must be a live NSView.
    pub unsafe fn attach(ns_view: *mut c_void) -> Option<Nav> {
        let mtm = MainThreadMarker::new()?;
        AnyClass::get(c"NSGlassEffectView")?;
        let view: Retained<NSView> = unsafe { Retained::retain(ns_view.cast())? };
        let target: Retained<Target> = unsafe { msg_send![Target::alloc(mtm), init] };
        let make = |tag: isize| {
            let t: &AnyObject = &target;
            let b = unsafe { NSButton::buttonWithTitle_target_action(&NSString::from_str(""), Some(t), Some(sel!(press:)), mtm) };
            b.setBezelStyle(NSBezelStyle::Glass);
            b.setControlSize(NSControlSize::ExtraLarge);
            b.setTag(tag);
            b.setRefusesFirstResponder(true);
            b.setFocusRingType(NSFocusRingType::None);
            b.setHidden(true);
            // The app is dark: so are its buttons, focused or not.
            b.setAppearance(NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }).as_deref());
            b.setContentTintColor(Some(&NSColor::whiteColor()));
            // Screen readers get the app's own copies of these buttons (gpui
            // shows them only its own tree): never two of each.
            b.setAccessibilityElement(false);
            view.addSubview(&b);
            b
        };
        let back = make(1);
        back.setImagePosition(NSCellImagePosition::ImageOnly);
        let next = make(2);
        next.setFont(Some(&label_font(15.0)));
        next.setImagePosition(NSCellImagePosition::ImageTrailing);
        Some(Nav { view, back, next, _target: target, shown: RefCell::new(None) })
    }

    /// Shows the left button with an SF Symbol ("chevron.left") or not, and
    /// the right one with its label, key and whether it can be clicked (None
    /// hides it). Cheap when nothing changed: the app calls it on every frame.
    pub fn set(&self, left: Option<&str>, next: Option<(&str, Option<&str>, bool)>) {
        let left = left.map(str::to_string);
        let next: Option<NextState> = next.map(|(l, k, e)| (l.to_string(), k.map(str::to_string), e));
        let bounds = self.view.bounds();
        let before = self.shown.borrow().as_ref().map(|(l, _, _)| l.clone());
        if self.shown.borrow().as_ref().is_some_and(|(l, n, r)| *l == left && *n == next && r.size.width == bounds.size.width && r.size.height == bounds.size.height) {
            return;
        }
        let flipped = self.view.isFlipped();
        let y = if flipped { bounds.size.height - MARGIN - HEIGHT } else { MARGIN };
        if let Some(name) = left.as_deref().filter(|n| before.as_ref().is_none_or(|b| b.as_deref() != Some(*n))) {
            self.back.setImage(symbol(name).as_deref());
        }
        self.back.setHidden(left.is_none());
        self.back.setFrame(CGRect::new(CGPoint::new(MARGIN, y), CGSize::new(HEIGHT, HEIGHT)));
        match &next {
            Some((label, key, enabled)) => {
                // White, or grey while it can't be pressed ("Checking…").
                let ink = if *enabled { NSColor::whiteColor() } else { NSColor::colorWithWhite_alpha(1.0, 0.4) };
                let font = label_font(15.0);
                let (fk, ck): (&NSString, &NSString) = unsafe { (NSFontAttributeName, NSForegroundColorAttributeName) };
                let (fo, co): (&AnyObject, &AnyObject) = (&font, &ink);
                let attrs = NSDictionary::from_slices(&[fk, ck], &[fo, co]);
                let title = unsafe { NSAttributedString::new_with_attributes(&NSString::from_str(&format!("{label} ")), &attrs) };
                self.next.setAttributedTitle(&title);
                self.next.setContentTintColor(Some(&ink));
                self.next.setImage(key.as_deref().map(|k| key_cap(k, ink.clone())).as_deref());
                self.next.setEnabled(*enabled);
                let w = (self.next.fittingSize().width + 24.0).max(132.0).ceil();
                self.next.setFrame(CGRect::new(CGPoint::new(bounds.size.width - MARGIN - w, y), CGSize::new(w, HEIGHT)));
                self.next.setHidden(false);
            }
            None => self.next.setHidden(true),
        }
        *self.shown.borrow_mut() = Some((left, next, bounds));
    }
}

impl Nav {
    /// Development: brings the window to the front ("front") or sends it a
    /// real click on a button ("back", "next"), through AppKit's event
    /// routing as a user's would go (`WINGSUIT_NAV_TEST` in the app).
    #[doc(hidden)]
    pub fn send_test_input(&self, what: &str) {
        use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSEventType};
        let Some(mtm) = MainThreadMarker::new() else { return };
        let Some(window) = self.view.window() else { return };
        let number = window.windowNumber();
        // In front and key, as when someone uses it.
        #[allow(deprecated)]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        window.makeKeyAndOrderFront(None);
        if what == "front" {
            return;
        }
        let button = if what == "back" { &self.back } else { &self.next };
        let f = button.frame();
        let center = self.view.convertPoint_toView(CGPoint::new(f.origin.x + f.size.width / 2.0, f.origin.y + f.size.height / 2.0), None);
        let mouse = |t| NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(t, center, NSEventModifierFlags::empty(), 0.0, number, None, 0, 1, 1.0);
        if let (Some(down), Some(up)) = (mouse(NSEventType::LeftMouseDown), mouse(NSEventType::LeftMouseUp)) {
            // The button waits for the release in its own loop: queue it first.
            NSApplication::sharedApplication(mtm).postEvent_atStart(&up, false);
            window.sendEvent(&down);
        }
    }
}

impl Drop for Nav {
    fn drop(&mut self) {
        self.back.removeFromSuperview();
        self.next.removeFromSuperview();
    }
}
