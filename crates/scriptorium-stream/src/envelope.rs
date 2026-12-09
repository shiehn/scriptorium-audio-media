//! Per-block fade decisions, for `Decide::PerBlock`.
//!
//! The reader decides once per block, at the block's start, from three things:
//!
//! * `t`, the clock;
//! * `have`, the frames loaded ahead of it, cut off at a fault;
//! * whether play is *normal*: `have > 0` and `have >= min(n + F, left)`.
//!   Here `n` is the block's length, `F` the fade length, and `left` the
//!   frames up to the end.
//!
//! # The rules
//!
//! * **Fresh**, the first block of a stream or after a switch: full gain if
//!   normal, else silent.
//! * **Full or fading in**, and not normal: fade out from `g0`, the gain of
//!   the last frame heard (frame `t − 1`). The fade-out runs over
//!   `len = min(have, F)` and ends at `t + have`.
//! * **Fading out**, before its end: it runs to its end, even if more data
//!   arrives. If fewer frames are there than were counted, the end moves to
//!   `t + have`, and `len` becomes `min(len, have)`.
//! * **Fading out**, at or past its end: fade in from 0 if normal, else silent.
//! * **Silent**: fade in from 0 once normal.
//!
//! # The line
//!
//! The level is a straight line from 0 to 1, computed in `f32` exactly as in
//! [`Env::level`]:
//!
//! * a fade-in: `(g0 + (f − from + 1) as f32 / F as f32).min(1.0)`;
//! * a fade-out: `g0 * (end − f) as f32 / len as f32`.
//!
//! The curve shapes the level afterwards, so `FadeCurve::Linear` plays the line
//! itself. Frames at level 1 are copied, with no multiplication. Frames at
//! level 0 are written as `+0.0`, and their data is not read.
//!
//! # A fade-out whose end moves earlier
//!
//! The fade-out keeps its starting gain `g0`. Its new start, `end − len`, lies
//! at or after the clock. So in this rare case the gain can step back *up* to
//! `g0`, before it falls to 0 at the new end.

/// Where the envelope is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Env {
    /// No block of this place has been decided yet.
    Fresh,
    /// Gain 0, waiting for a normal block.
    Silent,
    /// Rising from `g0`. The first frame at `from` already has gain
    /// `g0 + 1/F`.
    In { from: u64, g0: f32 },
    /// Gain 1.
    Full,
    /// Falling from `g0`, to 0 at `end`, over the last `len` frames before it.
    Out { end: u64, len: u64, g0: f32 },
}

/// What to do with the frames from one frame on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Run {
    /// Copy this many frames, at level 1.
    Copy(u64),
    /// Write `+0.0` for this many frames.
    Zero(u64),
    /// Multiply one frame by the curve at this level, which lies above 0
    /// and below 1.
    Fade(f32),
}

/// Play is normal for a block of `n` frames.
pub(crate) fn normal(have: u64, n: u64, full: u32, left: u64) -> bool {
    have > 0 && have >= n.saturating_add(u64::from(full)).min(left)
}

impl Env {
    /// The straight-line level at frame `f`, 0 to 1.
    pub fn level(self, f: u64, full: u32) -> f32 {
        match self {
            Env::Fresh | Env::Silent => 0.0,
            Env::Full => 1.0,
            Env::In { from, g0 } => {
                (g0 + (f.saturating_sub(from) + 1) as f32 / full as f32).min(1.0)
            }
            Env::Out { end, len, g0 } => {
                if f >= end {
                    0.0
                } else if f < end.saturating_sub(len) {
                    g0
                } else {
                    // `len` is at least 1 here, as `end − len <= f < end`.
                    g0 * (end - f) as f32 / len as f32
                }
            }
        }
    }

    /// The level of the last frame heard before time `t`, frame `t − 1`.
    pub fn last_level(self, t: u64, full: u32) -> f32 {
        match self {
            Env::In { from, g0 } if t <= from => g0,
            Env::Out { g0, .. } if t == 0 => g0,
            env => env.level(t.saturating_sub(1), full),
        }
    }

    /// No sound is left at time `t`, so a switch cuts nothing off.
    pub fn quiet(self, t: u64) -> bool {
        match self {
            Env::Fresh | Env::Silent => true,
            Env::Out { end, .. } => t >= end,
            Env::Full | Env::In { .. } => false,
        }
    }

    /// The frames from `f` on, as one run.
    pub fn run(self, f: u64, full: u32) -> Run {
        let one = |x: f32| {
            if x >= 1.0 {
                Run::Copy(1)
            } else if x > 0.0 {
                Run::Fade(x)
            } else {
                Run::Zero(1)
            }
        };
        match self {
            Env::Fresh | Env::Silent => Run::Zero(u64::MAX),
            Env::Full => Run::Copy(u64::MAX),
            Env::In { .. } => match one(self.level(f, full)) {
                // The line only rises, so it stays at 1.
                Run::Copy(_) => Run::Copy(u64::MAX),
                run => run,
            },
            Env::Out { end, len, g0 } => {
                let start = end.saturating_sub(len);
                if f >= end {
                    Run::Zero(u64::MAX)
                } else if f < start {
                    match one(g0) {
                        Run::Copy(_) => Run::Copy(start - f),
                        Run::Zero(_) => Run::Zero(start - f),
                        fade => fade,
                    }
                } else {
                    one(self.level(f, full))
                }
            }
        }
    }

    /// A fade-out moves its end earlier when frames that it counted are gone.
    /// The gain `g0` stays.
    pub fn shorten(self, t: u64, have: u64) -> Env {
        match self {
            Env::Out { end, len, g0 } if t.saturating_add(have) < end => Env::Out {
                end: t + have,
                len: len.min(have),
                g0,
            },
            env => env,
        }
    }

    /// The decision at the start of a block. Returns the envelope for the
    /// block, and whether a fade-out began.
    pub fn decide(self, t: u64, have: u64, normal: bool, full: u32) -> (Env, bool) {
        let fade_in = || {
            if normal {
                Env::In { from: t, g0: 0.0 }
            } else {
                Env::Silent
            }
        };
        match self {
            Env::Fresh => (if normal { Env::Full } else { Env::Silent }, false),
            Env::Silent => (fade_in(), false),
            Env::Full | Env::In { .. } => {
                let g0 = self.last_level(t, full);
                if !normal {
                    let out = Env::Out {
                        end: t.saturating_add(have),
                        len: have.min(u64::from(full)),
                        g0,
                    };
                    (out, true)
                } else if g0 >= 1.0 {
                    // The rise is over. The same gains follow, by the fast path.
                    (Env::Full, false)
                } else {
                    (self, false)
                }
            }
            Env::Out { .. } => match self.shorten(t, have) {
                Env::Out { end, .. } if t >= end => (fade_in(), false),
                out => (out, false),
            },
        }
    }

    /// A fade-out for leaving this place at time `t`: over `min(have, F)`
    /// frames from the gain of the last frame heard, or the fade-out already
    /// running. `None` if nothing is left to hear.
    pub fn leave(self, t: u64, have: u64, full: u32) -> Option<Env> {
        let out = match self {
            Env::Full | Env::In { .. } => {
                let len = have.min(u64::from(full));
                Env::Out {
                    end: t.saturating_add(len),
                    len,
                    g0: self.last_level(t, full),
                }
            }
            Env::Out { .. } => self.shorten(t, have),
            Env::Fresh | Env::Silent => return None,
        };
        (!out.quiet(t)).then_some(out)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    const F: u32 = 4;

    fn levels(env: Env, from: u64, count: u64) -> Vec<f32> {
        (from..from + count).map(|f| env.level(f, F)).collect()
    }

    #[test]
    fn a_fresh_start_plays_at_full_gain_only_when_normal() {
        assert_eq!(Env::Fresh.decide(0, 9, true, F), (Env::Full, false));
        assert_eq!(Env::Fresh.decide(0, 3, false, F), (Env::Silent, false));
    }

    #[test]
    fn a_fade_in_rises_over_one_fade_length() {
        let (env, _) = Env::Silent.decide(10, 20, true, F);
        assert_eq!(env, Env::In { from: 10, g0: 0.0 });
        assert_eq!(levels(env, 10, 6), [0.25, 0.5, 0.75, 1.0, 1.0, 1.0]);
        assert_eq!(env.decide(14, 20, true, F), (Env::Full, false));
        assert_eq!(env.decide(12, 20, true, F), (env, false));
    }

    #[test]
    fn a_late_block_fades_out_to_the_loaded_end() {
        let (env, started) = Env::Full.decide(20, 6, false, F);
        assert!(started);
        assert_eq!(
            env,
            Env::Out {
                end: 26,
                len: 4,
                g0: 1.0
            }
        );
        assert_eq!(levels(env, 20, 7), [1.0, 1.0, 1.0, 0.75, 0.5, 0.25, 0.0]);
    }

    #[test]
    fn a_fade_out_from_a_fade_in_starts_at_the_last_gain_heard() {
        let rising = Env::In { from: 0, g0: 0.0 };
        let (env, started) = rising.decide(2, 1, false, F);
        assert!(started);
        assert_eq!(
            env,
            Env::Out {
                end: 3,
                len: 1,
                g0: 0.5
            }
        );
        assert_eq!(levels(env, 2, 2), [0.5, 0.0]);
    }

    #[test]
    fn a_fade_out_runs_to_its_end_when_data_returns() {
        let env = Env::Out {
            end: 30,
            len: 4,
            g0: 1.0,
        };
        assert_eq!(env.decide(27, 500, true, F), (env, false));
        let (after, _) = env.decide(30, 500, true, F);
        assert_eq!(after, Env::In { from: 30, g0: 0.0 });
        assert_eq!(env.decide(31, 2, false, F), (Env::Silent, false));
    }

    #[test]
    fn an_end_that_moves_earlier_keeps_g0() {
        let env = Env::Out {
            end: 30,
            len: 4,
            g0: 1.0,
        };
        assert_eq!(env.level(27, F), 0.75);
        let (moved, _) = env.decide(27, 1, false, F);
        assert_eq!(
            moved,
            Env::Out {
                end: 28,
                len: 1,
                g0: 1.0
            }
        );
        // The documented step back up to g0.
        assert_eq!(moved.level(27, F), 1.0);
        assert_eq!(moved.level(28, F), 0.0);
    }

    #[test]
    fn short_fade_outs_cut_or_hold_one_frame() {
        let (none, _) = Env::Full.decide(5, 0, false, F);
        assert_eq!(levels(none, 5, 2), [0.0, 0.0]);
        let (one, _) = Env::Full.decide(5, 1, false, F);
        assert_eq!(levels(one, 5, 2), [1.0, 0.0]);
    }

    #[test]
    fn runs_copy_at_full_gain_and_skip_silence() {
        assert_eq!(Env::Full.run(5, F), Run::Copy(u64::MAX));
        assert_eq!(Env::Silent.run(5, F), Run::Zero(u64::MAX));
        let out = Env::Out {
            end: 10,
            len: 4,
            g0: 1.0,
        };
        assert_eq!(out.run(3, F), Run::Copy(3));
        assert_eq!(out.run(6, F), Run::Copy(1));
        assert_eq!(out.run(7, F), Run::Fade(0.75));
        assert_eq!(out.run(10, F), Run::Zero(u64::MAX));
        let rising = Env::In { from: 0, g0: 0.0 };
        assert_eq!(rising.run(1, F), Run::Fade(0.5));
        assert_eq!(rising.run(3, F), Run::Copy(u64::MAX));
    }

    #[test]
    fn leaving_fades_from_the_last_gain_or_is_quiet() {
        assert_eq!(
            Env::Full.leave(8, 100, F),
            Some(Env::Out {
                end: 12,
                len: 4,
                g0: 1.0
            })
        );
        assert_eq!(Env::Full.leave(8, 0, F), None);
        assert_eq!(Env::Silent.leave(8, 100, F), None);
    }

    #[test]
    fn normal_needs_a_block_and_a_fade_or_the_end() {
        assert!(!normal(0, 4, F, 0));
        assert!(normal(2, 4, F, 2));
        assert!(!normal(7, 4, F, 100));
        assert!(normal(8, 4, F, 100));
    }
}
