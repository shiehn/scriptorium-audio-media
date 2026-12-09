//! The level rule for late data, in per-frame decisions.
//!
//! `full` is the fade length F in frames. The level `k` runs from 0 to F.
//! `hand` (R) is the number of loaded frames, counting the one about to play.
//!
//! **The level changes first. Then the frame plays at the new level, and only
//! then does R drop by one.** With this order `k <= R` holds after every frame,
//! unless everything up to the end of the file is loaded:
//!
//! * `R = k`: the level drops to `k - 1`, and R becomes `k - 1`.
//! * `R = k + 1`: the level stays at `k`, and R becomes `k`.
//! * `R > k + 1`: the level rises to at most `k + 1`, and R is at least `k + 1`.
//!
//! So when data stops, the last loaded frame plays at level 0.
//!
//! Per-block decisions are in `envelope`. Both use `shape` for the curve.

use crate::FadeCurve;

/// The level for the coming frame.
///
/// `all`: everything up to the end of the file is loaded, so no fade is needed.
/// `leaving`: another place is ready and the old one must fade out.
pub(crate) fn next(k: u32, hand: u64, full: u32, all: bool, leaving: bool) -> u32 {
    let level = u64::from(k);
    if leaving || (!all && hand <= level) {
        k.saturating_sub(1)
    } else if all || hand > level + 1 {
        (k + 1).min(full)
    } else {
        k
    }
}

/// The gain at a straight-line level `x` from 0 to 1.
pub(crate) fn shape(x: f32, curve: FadeCurve) -> f32 {
    match curve {
        FadeCurve::Smooth => x * x * (3.0 - 2.0 * x),
        FadeCurve::Linear => x,
    }
}

/// The gain at level `k`.
pub(crate) fn gain(k: u32, full: u32, curve: FadeCurve) -> f32 {
    shape(k as f32 / full as f32, curve)
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    const F: u32 = 4;

    #[test]
    fn every_pair_of_level_and_hand_fades_to_zero() {
        for k0 in 0..=F {
            for hand0 in u64::from(k0)..=20 {
                let (mut k, mut hand) = (k0, hand0);
                while hand > 0 {
                    let new = next(k, hand, F, false, false);
                    assert!(new.abs_diff(k) <= 1 && new <= F);
                    (k, hand) = (new, hand - 1);
                    assert!(u64::from(k) <= hand, "k0 {k0}, hand0 {hand0}");
                }
                assert_eq!(k, 0, "k0 {k0}, hand0 {hand0}");
            }
        }
    }

    #[test]
    fn data_may_return_at_every_point() {
        for k0 in 0..=F {
            for hand0 in u64::from(k0).max(1)..=10 {
                for more in 0..=10 {
                    let k = next(k0, hand0, F, false, false);
                    let hand = hand0 - 1 + more;
                    assert!(u64::from(k) <= hand);
                }
            }
        }
    }

    #[test]
    fn the_end_of_the_file_is_not_faded() {
        assert_eq!(next(F, 1, F, true, false), F);
        for curve in [FadeCurve::Smooth, FadeCurve::Linear] {
            assert_eq!(gain(F, F, curve), 1.0);
            assert_eq!(gain(0, F, curve), 0.0);
            assert_eq!(shape(1.0, curve), 1.0);
            assert_eq!(shape(0.0, curve), 0.0);
        }
        assert_eq!(gain(1, F, FadeCurve::Linear), 0.25);
    }

    #[test]
    fn shape_and_gain_agree_bit_for_bit() {
        for k in 0..=F {
            for curve in [FadeCurve::Smooth, FadeCurve::Linear] {
                let x = k as f32 / F as f32;
                assert_eq!(gain(k, F, curve).to_bits(), shape(x, curve).to_bits());
            }
        }
    }
}
