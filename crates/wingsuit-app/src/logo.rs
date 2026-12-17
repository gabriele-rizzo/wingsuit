//! The Wingsuit logo (assets/logo.svg: three filled paths, a kite top and
//! two lower wings), rasterized with resvg (already in the build through
//! gpui) for the app icon and the tray, and served to GPUI's `svg()` for
//! the window.

use std::borrow::Cow;

use gpui_kit::{AssetSource, SharedString};

/// The logo's SVG source.
pub const SVG: &[u8] = include_bytes!("../assets/logo.svg");

/// Its asset path, for `svg().path(..)`.
pub const ASSET: &str = "wingsuit/logo.svg";

/// The logo's coverage (0..1, anti-aliased) on a `w` x `h` canvas, `height`
/// pixels tall and centred on (`cx`, `cy`).
pub fn coverage(w: usize, h: usize, cx: f32, cy: f32, height: f32) -> Vec<f32> {
    use resvg::{tiny_skia, usvg};
    let mut out = vec![0.0; w * h];
    let Ok(tree) = usvg::Tree::from_data(SVG, &usvg::Options::default()) else { return out };
    let Some(mut pixmap) = tiny_skia::Pixmap::new(w as u32, h as u32) else { return out };
    let size = tree.size();
    let k = height / size.height();
    let (x0, y0) = (cx - size.width() * k / 2.0, cy - height / 2.0);
    resvg::render(&tree, tiny_skia::Transform::from_row(k, 0.0, 0.0, k, x0, y0), &mut pixmap.as_mut());
    for (o, p) in out.iter_mut().zip(pixmap.pixels()) {
        *o = p.alpha() as f32 / 255.0;
    }
    out
}

/// GPUI Kit's icons plus the logo.
#[derive(Clone, Copy, Debug, Default)]
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if path == ASSET {
            return Ok(Some(Cow::Borrowed(SVG)));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut all = gpui_kit::assets::Assets.list(path)?;
        if ASSET.starts_with(path) {
            all.push(ASSET.into());
        }
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_logo_rasterizes_where_its_paths_are() {
        let n = 58;
        let c = coverage(n, n, 29.0, 29.0, 58.0);
        let at = |x: usize, y: usize| c[y * n + x];
        // The kite top's middle and a wing are solid, the gap under the
        // top's centre and the corners are empty.
        assert!(at(29, 15) > 0.99);
        assert!(at(6, 47) > 0.9);
        assert!(at(29, 30) < 0.01, "{}", at(29, 30));
        assert_eq!(at(0, 0), 0.0);
        assert_eq!(at(n - 1, 0), 0.0);
    }

    #[test]
    fn assets_serve_the_logo_and_the_icons() {
        assert_eq!(Assets.load(ASSET).unwrap().unwrap().as_ref(), SVG);
        assert!(Assets.list("wingsuit/").unwrap().iter().any(|p| p.as_ref() == ASSET));
    }
}