//! How a synthetic mouse drag moves, shared by the platform backends so a
//! `drag` behaves the same on Windows and macOS.
//!
//! Web canvases (Excalidraw, tldraw, Figma, diagram editors) are picky: they
//! ignore a press that's released before they've seen it, a pointer that
//! jumps from start to end, and a release right after the last move. So: rest
//! on the start point, press, rest, nudge past the app's drag threshold, move
//! in small steps at a hand-like pace, rest on the end point, release.

use std::time::Duration;

/// Rest on the start point before pressing (hover state, tool cursors).
pub const BEFORE_DOWN: Duration = Duration::from_millis(40);
/// Rest after pressing, before the first move (pointerdown handlers run).
pub const AFTER_DOWN: Duration = Duration::from_millis(90);
/// Between two moves.
pub const STEP: Duration = Duration::from_millis(12);
/// Rest on the end point before releasing (the last pointermove lands).
pub const BEFORE_UP: Duration = Duration::from_millis(90);
/// After releasing (pointerup handlers finish before anything else happens).
pub const AFTER_UP: Duration = Duration::from_millis(60);

/// The points a drag from `from` to `to` (screen units) moves through after
/// the press, ending on `to`: a few-unit nudge first (past drag thresholds),
/// then steps of about 8 units, 16 to 60 of them (a short drag still gets
/// enough moves; a long one stays under a second).
pub fn drag_path(from: (f64, f64), to: (f64, f64)) -> Vec<(f64, f64)> {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let dist = (dx * dx + dy * dy).sqrt();
    let mut path = Vec::new();
    // A nudge of 3 units along the way.
    const NUDGE: f64 = 3.0;
    let nudged = dist >= 8.0;
    if nudged {
        let k = NUDGE / dist;
        path.push((from.0 + dx * k, from.1 + dy * k));
    }
    let steps = ((dist / 8.0).ceil() as usize).clamp(16, 60);
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        // Ease in and out: slower at both ends, like a hand.
        let e = t * t * (3.0 - 2.0 * t);
        // (Never back behind the nudge.)
        if nudged && e * dist <= NUDGE && i < steps {
            continue;
        }
        path.push((from.0 + dx * e, from.1 + dy * e));
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_drag_still_gets_enough_moves_and_ends_on_the_target() {
        let p = drag_path((440.0, 280.0), (500.0, 340.0));
        assert!(p.len() >= 15, "{}", p.len());
        assert_eq!(*p.last().unwrap(), (500.0, 340.0));
        // The nudge is small: a few units from the start.
        let (nx, ny) = p[0];
        assert!(((nx - 440.0).powi(2) + (ny - 280.0).powi(2)).sqrt() < 4.0);
        // Never further than the target, always moving towards it.
        for w in p.windows(2) {
            assert!(w[1].0 >= w[0].0 && w[1].1 >= w[0].1);
        }
    }

    #[test]
    fn a_long_drag_stays_bounded() {
        let p = drag_path((0.0, 0.0), (3000.0, 0.0));
        assert!(p.len() <= 61);
        assert_eq!(*p.last().unwrap(), (3000.0, 0.0));
    }

    #[test]
    fn no_distance_is_just_the_steps_in_place() {
        let p = drag_path((5.0, 5.0), (5.0, 5.0));
        assert!(p.iter().all(|&q| q == (5.0, 5.0)));
    }
}
