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
}
