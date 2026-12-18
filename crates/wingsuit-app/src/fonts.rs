//! Wingsuit's typeface, bundled (assets/fonts, SIL Open Font License):
//! Geist.

use std::borrow::Cow;

use gpui_kit::component::theme::Theme;
use gpui_kit::App;

/// The interface's family.
pub const UI: &str = "Geist";

const FILES: [&[u8]; 3] = [
    include_bytes!("../../../assets/fonts/Geist-Regular.ttf"),
    include_bytes!("../../../assets/fonts/Geist-Medium.ttf"),
    include_bytes!("../../../assets/fonts/Geist-SemiBold.ttf"),
];

/// Load the fonts and make Geist the theme's (after `Theme::change`).
pub fn install(cx: &mut App) {
    if cx.text_system().add_fonts(FILES.iter().map(|f| Cow::Borrowed(*f)).collect()).is_err() {
        return;
    }
    Theme::global_mut(cx).font_family = UI.into();
}
