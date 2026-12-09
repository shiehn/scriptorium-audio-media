//! Places in a file, and the arithmetic of plans.
//!
//! A plan is a `Place` plus a clock `t` that starts at 0. Both halves compute
//! the file frame from them with the same function, `Place::frame_at`.

use std::fmt;

/// A loop from frame `start` up to, but not including, frame `end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loop {
    start: u64,
    end: u64,
}

impl Loop {
    /// `None` unless `start < end`.
    pub const fn new(start: u64, end: u64) -> Option<Loop> {
        if start < end {
            Some(Loop { start, end })
        } else {
            None
        }
    }

    /// The first frame of the loop.
    pub const fn start(&self) -> u64 {
        self.start
    }

    /// The frame after the last one of the loop.
    pub const fn end(&self) -> u64 {
        self.end
    }

    /// `(0, 0)` stands for "no loop".
    pub(crate) fn pack(looped: Option<Loop>) -> (u64, u64) {
        looped.map_or((0, 0), |l| (l.start, l.end))
    }
}

/// Where to play from, and the loop to play in.
///
/// A place before the loop runs into it. A place at or after the loop's end
/// plays on to the end of the file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Place {
    /// The first frame to play.
    pub frame: u64,
    /// The loop, if any.
    pub looped: Option<Loop>,
}

impl Place {
    pub(crate) fn check(&self, frames: u64) -> Result<(), OutOfRange> {
        check_loop(self.looped, frames)?;
        if self.frame <= frames {
            Ok(())
        } else {
            Err(OutOfRange)
        }
    }

    /// The file frame at time `t` of this plan.
    pub(crate) fn frame_at(&self, t: u64) -> u64 {
        // Counted from the loop's end, so that nothing overflows near the top of `u64`.
        match self.looped {
            Some(l) if self.frame < l.end && t >= l.end - self.frame => {
                l.start + (t - (l.end - self.frame)) % (l.end - l.start)
            }
            _ => self.frame.saturating_add(t),
        }
    }

    /// Frames until the end of the file. `u64::MAX` for a plan that loops.
    pub(crate) fn length(&self, frames: u64) -> u64 {
        match self.looped {
            Some(l) if self.frame < l.end => u64::MAX,
            _ => frames.saturating_sub(self.frame),
        }
    }

    /// Where a fault from file frame `k` on cuts this plan off: the first time
    /// at or after `t0` whose frame is `k` or later.
    ///
    /// Returns `u64::MAX` if the plan never plays such a frame. Without a loop
    /// the result can lie beyond the end, so compare it with `length`. O(1).
    pub(crate) fn bad_from(&self, k: u64, t0: u64) -> u64 {
        match self.looped {
            Some(l) if self.frame < l.end => {
                if k >= l.end {
                    return u64::MAX; // only frames below the loop's end ever play
                }
                // Times 0 to `intro` play the frames from `self.frame` up to the loop's end.
                let intro = l.end - self.frame;
                if t0 < intro {
                    let t = k.saturating_sub(self.frame).max(t0);
                    if t < intro {
                        return t;
                    }
                }
                let start = t0.max(intro);
                let round = l.end - l.start;
                let offset = (start - intro) % round;
                // The first bad offset within a round. Below `round`, as `k < l.end`.
                let bad = k.saturating_sub(l.start);
                if offset >= bad {
                    start
                } else {
                    start.saturating_add(bad - offset)
                }
            }
            _ => k.saturating_sub(self.frame).max(t0),
        }
    }
}

pub(crate) fn check_loop(looped: Option<Loop>, frames: u64) -> Result<(), OutOfRange> {
    match looped {
        Some(l) if l.end > frames => Err(OutOfRange),
        _ => Ok(()),
    }
}

/// The smaller of a 64-bit count and a `usize`.
pub(crate) fn clip(a: u64, b: usize) -> usize {
    a.min(b as u64) as usize
}

/// The frame or the loop's end lies beyond the end of the file. Nothing changed.
///
/// A frame equal to the file's length is allowed and means "ended".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfRange;

impl fmt::Display for OutOfRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the place lies beyond the end of the file")
    }
}

impl std::error::Error for OutOfRange {}

/// Why a loop change was refused. Nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoopError {
    /// The loop's end lies beyond the end of the file.
    OutOfRange,
    /// The stream has one lane ([`Lanes::One`](crate::Lanes::One)) and the
    /// reader plays from it. With one lane, a loop changes only with a seek.
    Playing,
}

impl From<OutOfRange> for LoopError {
    fn from(_: OutOfRange) -> Self {
        Self::OutOfRange
    }
}

/// So that `assert_eq!(error, OutOfRange)` still holds for a loop out of range.
impl PartialEq<OutOfRange> for LoopError {
    fn eq(&self, _: &OutOfRange) -> bool {
        *self == Self::OutOfRange
    }
}

impl fmt::Display for LoopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange => OutOfRange.fmt(f),
            Self::Playing => f.write_str("a loop cannot change while a stream with one lane plays"),
        }
    }
}

impl std::error::Error for LoopError {}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn plans_follow_their_loop() {
        let looped = Loop::new(3, 5);
        let at = |frame, t| Place { frame, looped }.frame_at(t);
        let heard: Vec<u64> = (0..8).map(|t| at(1, t)).collect();
        assert_eq!(heard, [1, 2, 3, 4, 3, 4, 3, 4]);
        assert_eq!(at(5, 4), 9, "a start at the loop's end plays on");
        assert_eq!(Place { frame: 5, looped }.length(9), 4);
        assert_eq!(Loop::new(4, 4), None);
    }

    #[test]
    fn loops_at_the_top_of_u64_follow_their_loop() {
        let (start, end) = (u64::MAX - 5, u64::MAX - 2);
        let looped = Loop::new(start, end);
        let heard: Vec<u64> = (0..9)
            .map(|t| {
                Place {
                    frame: start - 2,
                    looped,
                }
                .frame_at(t)
            })
            .collect();
        let want = [
            start - 2,
            start - 1,
            start,
            start + 1,
            start + 2,
            start,
            start + 1,
            start + 2,
            start,
        ];
        assert_eq!(heard, want);
        let late = Place {
            frame: start,
            looped,
        }
        .frame_at(u64::MAX - 1);
        assert_eq!(late, start + 2, "whole rounds of the 3-frame loop leave 2");
    }

    #[test]
    fn a_fault_cuts_a_plan_at_its_first_bad_frame() {
        let loops = [None, Loop::new(2, 5), Loop::new(0, 1), Loop::new(3, 7)];
        for frame in 0..9 {
            for looped in loops {
                let plan = Place { frame, looped };
                for k in 0..10 {
                    for t0 in 0..24 {
                        let want = (t0..80).find(|&t| plan.frame_at(t) >= k);
                        let got = plan.bad_from(k, t0);
                        match want {
                            Some(t) => assert_eq!(got, t, "{plan:?}, k {k}, t0 {t0}"),
                            None => assert_eq!(got, u64::MAX, "{plan:?}, k {k}, t0 {t0}"),
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn loop_errors_compare_with_out_of_range() {
        assert_eq!(LoopError::from(OutOfRange), OutOfRange);
        assert_ne!(LoopError::Playing, OutOfRange);
    }
}
