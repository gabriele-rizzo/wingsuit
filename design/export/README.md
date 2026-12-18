# Wingsuit design export

From the Wingsuit Design Inventory canvas. PNGs are @2x unless the name says otherwise.

## boards/
Full boards as images: `01-logo`, `02-menu-bar-tray-icons`, `03-typefaces`, `04-pills-and-keys`, `05-overlay-live-caption`, `06-overlay-edge-glow`, `07-overlay-cursor-confirm-stop`.

## logo/
- `mark-dark.svg`, `mark-light.svg`: the kite-and-wings mark, vector.
- `app-icon-light.svg`, `app-icon-dark.svg`: 1024 px rounded square (corner radius 185/824, as in `art.rs`), mark at 58% height.
- `wordmark-light@2x.png`, `wordmark-dark@2x.png`: mark + "Wingsuit" in Montserrat 600, transparent. No SVG yet: the text still needs converting to outlines.
- PNGs of every SVG at 2x, transparent.

## tray/
- `macos-template/tray-<state>Template.svg|png|@2x.png`: black on transparent, 18 pt. The `Template` suffix makes macOS tint them for light and dark menu bars.
- `windows/tray-<state>.svg|png|@2x.png`: white mark, coloured status dot (mint = listening, rose = error).
- States: ready, listening, paused (45% opacity), error.
- `mic-glyph.svg`: the "being heard" mark.

## type/
- `type.css`: font stacks and the type scale. Geist for the UI, Geist Mono for live text, captions, keys and labels, Montserrat for the wordmark only.
- No font files are included here.

## Pills & keys, overlays
These are in `boards/` as images; their exact values (colours, sizes, radii) are on the canvas.
