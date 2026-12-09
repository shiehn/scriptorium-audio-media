//! The buffer between the tap and the writer.
//!
//! One thread pushes, one thread reads. Samples are relaxed atomics, published
//! by `written`. Lost frames take no sample space: they travel as marks that
//! say "at this position, insert this many frames", and a mark is published
//! before the samples that follow it.
#![forbid(unsafe_code)]

use std::sync::{Mutex, PoisonError};

use crate::report::{Ended, GapCause};
use crate::sync::Ordering::{AcqRel, Acquire, Relaxed, Release};
use crate::sync::{Arc, AtomicBool, AtomicU32, AtomicU64};

pub(crate) const MAX_CHANNELS: usize = 8;

/// Lost frames by cause, in the order of `GapCause::ALL`.
pub(crate) type Lost = [u64; 3];

pub(crate) fn sum(lost: &Lost) -> u64 {
    lost.iter().fold(0, |a, b| a.saturating_add(*b))
}

/// Deliberate mistakes for the loom models.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RingMutant {
    WrittenRelaxed,
    ReadBeforeCopy,
    MarkAfterWritten,
    EndedRelaxed,
    WrittenBeforeTotals,
    FreeFromTap,
}

pub(crate) struct RingConfig {
    pub channels: usize,
    /// In frames.
    pub capacity: usize,
    pub max_block: usize,
    /// A longer gap ends the take.
    pub gap_limit: u64,
    pub marks: usize,
    #[cfg(test)]
    pub mutant: Option<RingMutant>,
}

struct Mark {
    at: AtomicU64,
    lost: [AtomicU64; 3],
}

pub(crate) struct Shared {
    samples: Box<[AtomicU32]>,
    capacity: u64,
    written: AtomicU64,
    read: AtomicU64,
    marks: Box<[Mark]>,
    marks_written: AtomicU64,
    marks_read: AtomicU64,
    /// All frames ever lost. Only grows. What the marks do not account for is
    /// the gap at the very end.
    totals: [AtomicU64; 3],
    /// Set by the tap, as an `Ended` code. Zero while recording.
    ended: AtomicU32,
    /// Set by a monitor.
    stop_request: AtomicU32,
    /// Set by the writer: nothing more is wanted.
    closed: AtomicBool,
    #[cfg(test)]
    mutant: Option<RingMutant>,
    #[cfg(all(test, loom))]
    pub(crate) freed: crate::loom_tests::FreedBy,
}

impl Shared {
    fn new(config: &RingConfig) -> Self {
        let zero = || AtomicU64::new(0);
        Self {
            // Written one by one, so that the memory is really there.
            samples: (0..config.capacity * config.channels)
                .map(|_| AtomicU32::new(0))
                .collect(),
            capacity: config.capacity as u64,
            written: zero(),
            read: zero(),
            marks: (0..config.marks)
                .map(|_| Mark {
                    at: zero(),
                    lost: [zero(), zero(), zero()],
                })
                .collect(),
            marks_written: zero(),
            marks_read: zero(),
            totals: [zero(), zero(), zero()],
            ended: AtomicU32::new(0),
            stop_request: AtomicU32::new(0),
            closed: AtomicBool::new(false),
            #[cfg(test)]
            mutant: config.mutant,
            #[cfg(all(test, loom))]
            freed: crate::loom_tests::FreedBy::default(),
        }
    }

    fn empty() -> Self {
        Self::new(&RingConfig {
            channels: 0,
            capacity: 0,
            max_block: 0,
            gap_limit: 0,
            marks: 0,
            #[cfg(test)]
            mutant: None,
        })
    }

    #[cfg(test)]
    fn is(&self, mutant: RingMutant) -> bool {
        self.mutant == Some(mutant)
    }

    #[cfg(not(test))]
    const fn is(&self, _: RingMutant) -> bool {
        false
    }

    /// How full the buffer is, 0.0 to 1.0.
    pub(crate) fn fill(&self) -> f32 {
        let read = self.read.load(Acquire);
        let used = self.written.load(Acquire).saturating_sub(read);
        (used as f32 / self.capacity.max(1) as f32).min(1.0)
    }

    pub(crate) fn lost(&self) -> u64 {
        self.totals
            .iter()
            .fold(0, |a, t| a.saturating_add(t.load(Relaxed)))
    }

    pub(crate) fn ended(&self) -> Option<Ended> {
        Ended::from_code(self.ended.load(Acquire))
            .or_else(|| Ended::from_code(self.stop_request.load(Acquire)))
    }

    pub(crate) fn request_stop(&self, why: Ended) {
        let _ = self
            .stop_request
            .compare_exchange(0, why.code(), AcqRel, Acquire);
    }
}

pub(crate) fn ring(config: &RingConfig) -> (Tap, Reader) {
    let shared = Arc::new(Shared::new(config));
    let tap = Tap {
        shared: Arc::clone(&shared),
        channels: config.channels,
        capacity: config.capacity,
        max_block: config.max_block,
        gap_limit: config.gap_limit,
        written: 0,
        position: 0,
        read_seen: 0,
        marks_written: 0,
        marks_read_seen: 0,
        pending: [0; 3],
        totals: [0; 3],
        skip: 0,
        left: None,
        started: false,
        done: false,
    };
    let reader = Reader {
        shared,
        channels: config.channels,
        capacity: config.capacity,
        read: 0,
        position: 0,
        marks_read: 0,
        lost_seen: [0; 3],
        stop: None,
    };
    (tap, reader)
}

/// What [`Tap::push`] did with a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Pushed {
    /// Everything inside the take was stored.
    Stored,
    /// The buffer was full. The frames that did not fit become silence.
    Overflowed {
        /// How many frames did not fit.
        frames: usize,
    },
    /// The block had the wrong shape.
    Rejected,
    /// The take has ended; nothing was stored after its end.
    Closed,
}

/// The audio thread's half.
///
/// No method, nor dropping it, allocates, frees, locks, makes a system call or
/// panics. (An `AsRef` of your own that does is outside this promise.)
pub struct Tap {
    shared: Arc<Shared>,
    channels: usize,
    capacity: usize,
    max_block: usize,
    gap_limit: u64,
    written: u64,
    /// `written` modulo the capacity.
    position: usize,
    read_seen: u64,
    marks_written: u64,
    marks_read_seen: u64,
    pending: Lost,
    totals: Lost,
    skip: u64,
    left: Option<u64>,
    started: bool,
    done: bool,
}

impl Tap {
    /// Stores one block, one slice per channel.
    ///
    /// If the channel count is wrong, the lengths differ or the block is too
    /// large, the longest length is recorded as a
    /// [`Rejected`](GapCause::Rejected) gap, so time stays right.
    pub fn push<C: AsRef<[f32]>>(&mut self, channels: &[C]) -> Pushed {
        if self.is_closed() {
            return Pushed::Closed;
        }
        // `as_ref` is called once per channel, so it cannot change its mind.
        let mut input: [&[f32]; MAX_CHANNELS] = [&[]; MAX_CHANNELS];
        let mut longest = 0;
        let mut shortest = usize::MAX;
        for (i, channel) in channels.iter().enumerate() {
            let slice = channel.as_ref();
            longest = longest.max(slice.len());
            shortest = shortest.min(slice.len());
            if let Some(place) = input.get_mut(i) {
                *place = slice;
            }
        }
        let good =
            channels.len() == self.channels && longest == shortest && longest <= self.max_block;
        let (skip, take, ends) = self.window(longest as u64);
        let result = if good {
            match self.store(&input, skip as usize, take as usize) {
                0 => Pushed::Stored,
                frames => Pushed::Overflowed { frames },
            }
        } else {
            self.lose(GapCause::Rejected, take);
            Pushed::Rejected
        };
        if ends {
            self.end(Ended::Normal);
        }
        result
    }

    /// Frames were lost here. The file gets this much silence.
    ///
    /// A gap of more than 60 seconds ends the take instead.
    pub fn lost(&mut self, frames: u64) {
        if self.is_closed() {
            return;
        }
        let (_, take, ends) = self.window(frames);
        self.lose(GapCause::Device, take);
        if ends {
            self.end(Ended::Normal);
        }
    }

    /// Skips the next `frames` frames, pushed or lost, then starts recording.
    /// Has no effect once recording has started.
    pub fn start_after(&mut self, frames: u64) {
        if !self.started {
            self.skip = frames;
        }
    }

    /// Ends the take normally after `frames` more frames, pushed, lost or
    /// skipped, counted from this call. May fall inside a block.
    pub fn stop_after(&mut self, frames: u64) {
        if frames == 0 {
            self.end(Ended::Normal);
        } else {
            self.left = Some(frames);
        }
    }

    /// Ends the take now. Dropping the tap without this ends it as
    /// [`Ended::TapDropped`].
    pub fn end(&mut self, why: Ended) {
        if self.done {
            return;
        }
        self.done = true;
        let order = if self.shared.is(RingMutant::EndedRelaxed) {
            Relaxed
        } else {
            Release
        };
        self.shared.ended.store(why.code(), order);
    }

    fn is_closed(&mut self) -> bool {
        if !self.done && self.shared.closed.load(Relaxed) {
            self.done = true;
        }
        self.done
    }

    /// Moves time on. Returns the frames to skip, the frames to take after
    /// them, and whether the take ends there.
    fn window(&mut self, frames: u64) -> (u64, u64, bool) {
        let skip = self.skip.min(frames);
        self.skip = self.skip.saturating_sub(skip);
        let mut end = frames;
        let mut ends = false;
        if let Some(left) = self.left.as_mut() {
            end = frames.min(*left);
            *left = left.saturating_sub(end);
            ends = *left == 0;
        }
        let take = end.saturating_sub(skip);
        self.started |= take > 0;
        (skip, take, ends)
    }

    fn lose(&mut self, cause: GapCause, frames: u64) {
        if frames == 0 {
            return;
        }
        let i = cause.index();
        if let (Some(pending), Some(total), Some(shared)) = (
            self.pending.get_mut(i),
            self.totals.get_mut(i),
            self.shared.totals.get(i),
        ) {
            *pending = pending.saturating_add(frames);
            *total = total.saturating_add(frames);
            shared.store(*total, Release);
        }
        if sum(&self.pending) > self.gap_limit {
            self.end(Ended::GapTooLong);
        }
    }

    /// Stores what fits and returns how many frames did not.
    fn store(&mut self, input: &[&[f32]; MAX_CHANNELS], from: usize, take: usize) -> usize {
        let mut free = self.free();
        if free < take {
            self.read_seen = self.shared.read.load(Acquire);
            free = self.free();
        }
        let mut fits = free.min(take);
        let gap = fits > 0 && sum(&self.pending) > 0;
        let late = self.shared.is(RingMutant::MarkAfterWritten);
        let at = self.written;
        if gap && !late && !self.publish_mark(at) {
            fits = 0;
        }
        if fits > 0 {
            let first = fits.min(self.capacity.saturating_sub(self.position));
            self.copy(input, from, self.position, first);
            let rest = fits.saturating_sub(first);
            self.copy(input, from.saturating_add(first), 0, rest);
            self.position = if rest > 0 || self.position.saturating_add(first) == self.capacity {
                rest
            } else {
                self.position.saturating_add(first)
            };
            self.written = self.written.wrapping_add(fits as u64);
            let order = if self.shared.is(RingMutant::WrittenRelaxed) {
                Relaxed
            } else {
                Release
            };
            self.shared.written.store(self.written, order);
            if gap && late {
                self.publish_mark(at);
            }
        }
        let over = take.saturating_sub(fits);
        self.lose(GapCause::Overflow, over as u64);
        over
    }

    fn free(&self) -> usize {
        let used = self.written.wrapping_sub(self.read_seen) as usize;
        self.capacity.saturating_sub(used)
    }

    fn copy(&self, input: &[&[f32]; MAX_CHANNELS], from: usize, position: usize, n: usize) {
        let width = self.channels.max(1);
        let start = position.saturating_mul(width);
        let end = start.saturating_add(n.saturating_mul(width));
        let Some(cells) = self.shared.samples.get(start..end) else {
            return;
        };
        let until = from.saturating_add(n);
        if width == 2 {
            let [left, right, ..] = input;
            let (Some(left), Some(right)) = (left.get(from..until), right.get(from..until)) else {
                return;
            };
            let (frames, _) = cells.as_chunks::<2>();
            for (([a, b], l), r) in frames.iter().zip(left).zip(right) {
                a.store(l.to_bits(), Relaxed);
                b.store(r.to_bits(), Relaxed);
            }
            return;
        }
        for (c, channel) in input.iter().take(width).enumerate() {
            let Some(channel) = channel.get(from..until) else {
                return;
            };
            for (cell, sample) in cells.iter().skip(c).step_by(width).zip(channel) {
                cell.store(sample.to_bits(), Relaxed);
            }
        }
    }

    /// Publishes the pending gap. False if every mark is in use.
    fn publish_mark(&mut self, at: u64) -> bool {
        let count = self.shared.marks.len() as u64;
        if self.marks_written.wrapping_sub(self.marks_read_seen) >= count {
            self.marks_read_seen = self.shared.marks_read.load(Acquire);
            if self.marks_written.wrapping_sub(self.marks_read_seen) >= count {
                return false;
            }
        }
        let slot = self.marks_written.checked_rem(count).unwrap_or(0) as usize;
        let Some(mark) = self.shared.marks.get(slot) else {
            return false;
        };
        mark.at.store(at, Relaxed);
        for (cell, lost) in mark.lost.iter().zip(&self.pending) {
            cell.store(*lost, Relaxed);
        }
        self.marks_written = self.marks_written.wrapping_add(1);
        self.shared.marks_written.store(self.marks_written, Release);
        self.pending = [0; 3];
        true
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        // The writer's clone, or the graveyard's, outlives ours, so dropping
        // `shared` after this is one atomic decrement.
        self.end(Ended::TapDropped);
    }
}

/// What the reader found next.
#[derive(Debug, PartialEq)]
pub(crate) enum Piece {
    Nothing,
    Samples(usize),
    Lost(Lost),
    End(Ended),
}

struct Stop {
    why: Ended,
    totals: Lost,
    written: u64,
}

/// The writer's end of the buffer.
pub(crate) struct Reader {
    shared: Arc<Shared>,
    channels: usize,
    capacity: usize,
    read: u64,
    position: usize,
    marks_read: u64,
    lost_seen: Lost,
    stop: Option<Stop>,
}

impl Reader {
    pub(crate) fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }

    /// Copies up to `max` frames into `out`, one `Vec` per channel, or returns
    /// the gap that comes first.
    pub(crate) fn next(&mut self, out: &mut [Vec<f32>], max: usize) -> Piece {
        if self.stop.is_none() {
            if let Some(why) = Ended::from_code(self.shared.ended.load(Acquire)) {
                self.snapshot(why);
            } else if let Some(why) = Ended::from_code(self.shared.stop_request.load(Acquire)) {
                self.close(why);
            }
        }
        // `written` before `marks_written`: every sample we see has its mark.
        let written = match &self.stop {
            Some(stop) => stop.written,
            None => self.shared.written.load(Acquire),
        };
        let mut until = written;
        if self.shared.marks_written.load(Acquire) > self.marks_read {
            let slot = (self.marks_read % self.shared.marks.len() as u64) as usize;
            let mark = &self.shared.marks[slot];
            let at = mark.at.load(Relaxed);
            if at <= self.read {
                let lost = [0, 1, 2].map(|i| mark.lost[i].load(Relaxed));
                self.marks_read += 1;
                self.shared.marks_read.store(self.marks_read, Release);
                return self.lose(lost);
            }
            until = until.min(at);
        }
        let n = (until.saturating_sub(self.read) as usize)
            .min(max)
            .min(self.capacity - self.position);
        if n > 0 {
            self.copy(out, n);
            return Piece::Samples(n);
        }
        match &self.stop {
            Some(stop) if max > 0 => {
                let why = stop.why;
                let tail = [0, 1, 2].map(|i| stop.totals[i].saturating_sub(self.lost_seen[i]));
                if sum(&tail) > 0 {
                    self.lose(tail)
                } else {
                    Piece::End(why)
                }
            }
            _ => Piece::Nothing,
        }
    }

    fn lose(&mut self, lost: Lost) -> Piece {
        for (seen, lost) in self.lost_seen.iter_mut().zip(&lost) {
            *seen = seen.saturating_add(*lost);
        }
        Piece::Lost(lost)
    }

    fn copy(&mut self, out: &mut [Vec<f32>], n: usize) {
        let early = self.shared.is(RingMutant::ReadBeforeCopy);
        let next = self.read + n as u64;
        if early {
            self.shared.read.store(next, Release);
        }
        let start = self.position * self.channels;
        let cells = &self.shared.samples[start..start + n * self.channels];
        for (c, channel) in out.iter_mut().take(self.channels).enumerate() {
            let cells = cells.iter().skip(c).step_by(self.channels);
            for (sample, cell) in channel.iter_mut().zip(cells) {
                *sample = f32::from_bits(cell.load(Relaxed));
            }
        }
        if !early {
            self.shared.read.store(next, Release);
        }
        self.read = next;
        self.position = (self.position + n) % self.capacity;
    }

    /// Fixes where the take ends. `totals` is read before `written`, so a gap
    /// is never counted without the samples before it.
    fn snapshot(&mut self, why: Ended) {
        let early = self
            .shared
            .is(RingMutant::WrittenBeforeTotals)
            .then(|| self.shared.written.load(Acquire));
        let totals = [0, 1, 2].map(|i| self.shared.totals[i].load(Acquire));
        let written = early.unwrap_or_else(|| self.shared.written.load(Acquire));
        self.stop = Some(Stop {
            why,
            totals,
            written,
        });
    }

    /// Takes nothing more from the tap; what is in the buffer can still be
    /// read. False if the take had already ended.
    pub(crate) fn close(&mut self, why: Ended) -> bool {
        if self.stop.is_some() {
            return false;
        }
        self.shared.closed.store(true, Release);
        self.snapshot(why);
        true
    }

    /// Takes nothing more, and gives up what is in the buffer. Returns how
    /// many frames of sound that was.
    pub(crate) fn discard(&mut self) -> u64 {
        self.shared.closed.store(true, Release);
        let written = match &self.stop {
            Some(stop) => stop.written,
            None => self.shared.written.load(Acquire),
        };
        let left = written.saturating_sub(self.read);
        self.read = written;
        left
    }

    /// Gives up this end's share of the memory, keeping it alive in `grave`
    /// while anything else still uses it.
    pub(crate) fn retire(&mut self, grave: &Graveyard) {
        self.shared.closed.store(true, Release);
        let shared = std::mem::replace(&mut self.shared, Arc::new(Shared::empty()));
        if shared.is(RingMutant::FreeFromTap) {
            drop(shared);
        } else {
            grave.bury(shared);
        }
    }
}

#[cfg(not(all(test, loom)))]
impl Drop for Reader {
    fn drop(&mut self) {
        self.retire(&GRAVEYARD);
    }
}

/// Buffers whose reader is gone while a tap or monitor may still use them.
/// The tap never touches this.
pub(crate) struct Graveyard(Mutex<Vec<Arc<Shared>>>);

impl Graveyard {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn bury(&self, mut shared: Arc<Shared>) {
        // If ours is the only clone, the tap is gone and we free it here.
        if Arc::get_mut(&mut shared).is_none() {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(shared);
        }
    }

    /// Frees what nobody else uses. Returns how many remain.
    pub(crate) fn sweep(&self) -> usize {
        let mut list = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        list.retain_mut(|shared| Arc::get_mut(shared).is_none());
        list.len()
    }
}

static GRAVEYARD: Graveyard = Graveyard::new();

/// Frees buffers whose writer was dropped before their tap or monitors.
/// [`start`](crate::start) does this too. Do not call it on the audio thread.
pub fn free_unused() {
    GRAVEYARD.sweep();
}
