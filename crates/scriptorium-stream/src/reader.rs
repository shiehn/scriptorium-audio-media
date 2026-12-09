//! The half for the audio thread.

use crate::FadeCurve;
use crate::fade;
use crate::place::{Loop, OutOfRange, Place, check_loop, clip};
use crate::shared::{CLOCK, Card, Kind, Lane, NONE, Shared, Words, kind};
use crate::source::{Fault, Info};
use crate::sync::{Arc, Ordering};

/// How a seek will begin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seek {
    /// The place was prepared and starts on the next frame, at full level.
    Exact,
    /// The place must load first.
    Loading,
}

/// What one [`Reader::read`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    /// Frames of the file played, including faded ones.
    pub played: usize,
    /// The state after this block.
    pub state: State,
}

/// What the reader is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum State {
    /// Playing, or ready to.
    Playing,
    /// Waiting for the first data, or for the place of a `seek`.
    Loading,
    /// Data is late: the sound is fading or silent.
    Late,
    /// The last frame has been played. `seek` starts again.
    Ended,
    /// Reading failed, and the audio before the fault has been played.
    /// The clock stands still in this state.
    Failed(Fault),
}

/// Totals since creation. If all are zero, every frame was bit-exact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    /// Times that data ran late.
    pub late_events: u64,
    /// Silent frames because data was late.
    pub late_frames: u64,
    /// Silent frames while a start or seek was loading.
    pub loading_frames: u64,
    /// Frames played below full level.
    pub faded_frames: u64,
}

/// The playing half. No method, nor `Drop`, waits, allocates, frees, locks,
/// makes a system call or panics.
pub struct Reader {
    shared: Arc<Shared>,
    info: Info,
    /// The fade length in frames.
    full: u32,
    /// The shape of every fade.
    curve: FadeCurve,
    /// The lane in use. The other one belongs to the feeder or is on offer.
    lane: usize,
    plan: Place,
    len: u64,
    /// The plan's clock. Never above `len`.
    t: u64,
    pub(crate) live: bool,
    /// No frame of this plan has passed yet, so it may start at full level.
    pub(crate) fresh: bool,
    dipping: bool,
    /// `paused` was called since the last `read`.
    rest: bool,
    /// The level, 0 to `full`.
    k: u32,
    /// Frames of the old sound still to fade out after an unprepared seek.
    pub(crate) tail: u32,
    tail_t: u64,
    /// A splice that came too late.
    refused: u64,
    /// The whole report must be published, not just the clock.
    changed: bool,
    pub(crate) words: Words,
    counters: Counters,
}

impl Reader {
    pub(crate) fn new(
        shared: Arc<Shared>,
        info: Info,
        full: u32,
        curve: FadeCurve,
        words: Words,
    ) -> Self {
        Self {
            shared,
            info,
            full,
            curve,
            lane: 0,
            plan: words.plan,
            len: words.plan.length(info.frames),
            t: 0,
            live: false,
            fresh: true,
            dipping: false,
            rest: false,
            k: 0,
            tail: 0,
            tail_t: 0,
            refused: NONE,
            changed: false,
            words,
            counters: Counters::default(),
        }
    }

    /// Fills one slice per channel at the file's own rate and moves the clock on.
    ///
    /// The shortest slice sets the block size. Anything beyond it, and any
    /// slice beyond the stream's channels, is filled with silence.
    /// With no slices it does nothing.
    pub fn read(&mut self, outs: &mut [&mut [f32]]) -> Block {
        let n = outs.iter().map(|o| o.len()).min().unwrap_or(0);
        for (channel, out) in outs.iter_mut().enumerate() {
            let used = if channel < self.info.channels { n } else { 0 };
            out[used..].fill(0.0);
        }
        let used = outs.len().min(self.info.channels);
        let outs = &mut outs[..used];
        let before = self.t;
        let (mut done, mut played) = (0, 0);
        // Every segment is at least one frame long, so this ends.
        while done < n {
            let (run, sounded) = self.segment(outs, done, n - done);
            done += run;
            if sounded {
                played += run;
            }
        }
        // Only after copying: the feeder may now overwrite what was played.
        if self.changed {
            self.publish();
        } else if self.t != before {
            self.shared.report.store_one(CLOCK, self.t);
        }
        Block {
            played,
            state: self.state(),
        }
    }

    /// Plays 1 to `left` frames. Returns how many, and whether they sounded.
    fn segment(&mut self, outs: &mut [&mut [f32]], at: usize, left: usize) -> (usize, bool) {
        let rest = std::mem::take(&mut self.rest);
        let (limit, leaving) = self.consider(left, rest);
        if !self.live && self.tail > 0 {
            return (self.play_tail(outs, at, limit), true);
        }
        let to_end = self.len - self.t;
        if to_end == 0 {
            silence(outs, at, limit);
            return (limit, false);
        }
        let mut run = clip(to_end, limit);
        let full = u64::from(self.full);
        let fault = self.fault(); // before `written`, which is then final
        let lane = &self.shared.lanes[self.lane];
        let hand = if self.live {
            lane.written().saturating_sub(self.t)
        } else {
            0
        };
        let all = hand >= to_end;

        if hand == 0 || (self.k == 0 && hand < 2 * full && !all) {
            if hand > 0 {
                run = clip(hand, run);
            }
            silence(outs, at, run);
            self.k = 0;
            if hand == 0 && fault.is_some() {
                return (run, false); // the clock stands still
            }
            self.t += run as u64;
            self.fresh = false;
            if self.live {
                self.counters.late_frames += run as u64;
            } else {
                self.counters.loading_frames += run as u64;
            }
            return (run, false);
        }

        run = clip(hand, run);
        self.fresh = false;
        let exact = if all { hand } else { hand.saturating_sub(full) };
        if self.k == self.full && !leaving && exact > 0 {
            run = clip(exact, run);
            let index = lane.index(self.t);
            for (channel, out) in outs.iter_mut().enumerate() {
                lane.read(channel, index, &mut out[at..at + run]);
            }
            self.t += run as u64;
            return (run, true);
        }

        // One fade at most, so that the fast path gets its turn again.
        run = run.min(self.full as usize);
        if leaving {
            run = run.min(self.k as usize);
        }
        for i in 0..run {
            let k = fade::next(self.k, hand - i as u64, self.full, all, leaving);
            if k < self.k && !leaving && !self.dipping {
                self.dipping = true;
                if fault.is_none() {
                    self.counters.late_events += 1;
                }
            }
            self.k = k;
            if k == self.full {
                self.dipping = false;
            } else {
                self.counters.faded_frames += 1;
            }
            put(
                lane,
                outs,
                at + i,
                self.t + i as u64,
                k,
                self.full,
                self.curve,
            );
        }
        self.t += run as u64;
        (run, true)
    }

    /// Goes on fading out the old place while the clock runs in the new one.
    fn play_tail(&mut self, outs: &mut [&mut [f32]], at: usize, run: usize) -> usize {
        let lane = &self.shared.lanes[self.lane];
        for i in 0..run {
            self.k = self.k.saturating_sub(1);
            put(
                lane,
                outs,
                at + i,
                self.tail_t + i as u64,
                self.k,
                self.full,
                self.curve,
            );
        }
        self.tail -= run as u32;
        self.tail_t += run as u64;
        self.t = self.t.saturating_add(run as u64).min(self.len);
        self.fresh = false;
        self.counters.faded_frames += run as u64;
        run
    }

    /// The open offer, unless it is a prepared place or an outdated one.
    fn offered(&self) -> Option<(u64, Card)> {
        let token = self.shared.offer.peek();
        if token == NONE || kind(token) == Kind::Prepared {
            return None;
        }
        let card = self.shared.lanes[1 - self.lane].card();
        (card.cmd == self.words.cmd).then_some((token, card))
    }

    /// No old sound is left that a switch would cut off.
    fn quiet(&self, rest: bool) -> bool {
        rest || if self.live {
            self.k == 0 || self.t >= self.len
        } else {
            self.tail == 0
        }
    }

    /// The offered lane lets the place that the reader waits for sound at once.
    fn load_ready(&self, rest: bool) -> bool {
        let need = u64::from(self.full) * if self.fresh { 1 } else { 2 };
        !self.live
            && self.t < self.len
            && (self.fresh || self.quiet(rest))
            && holds(&self.shared.lanes[1 - self.lane], self.t, need, self.len)
    }

    /// Switches lanes if it is time to. Returns how many frames may be played
    /// before looking again, and whether the old place must fade out.
    fn consider(&mut self, left: usize, rest: bool) -> (usize, bool) {
        if let Some((token, card)) = self.offered() {
            match kind(token) {
                Kind::Load => {
                    if self.load_ready(rest) && self.take(token) {
                        self.live = true;
                        self.tail = 0;
                        self.dipping = false;
                        self.k = if self.fresh { self.full } else { 0 };
                    }
                }
                Kind::Jump => {
                    if !self.quiet(rest) {
                        if self.live {
                            return (left, true);
                        }
                    } else if self.take(token) {
                        self.begin(card.plan);
                    }
                }
                Kind::Splice if self.live && token != self.refused => {
                    if self.t < card.at {
                        return (clip(card.at - self.t, left), false);
                    }
                    let t = self.t - card.at;
                    let len = card.plan.length(self.info.frames);
                    let lane = &self.shared.lanes[1 - self.lane];
                    if card.plan.frame_at(t) != self.plan.frame_at(self.t) {
                        self.refused = token;
                    } else if holds(lane, t, u64::from(self.full), len) && self.take(token) {
                        (self.plan, self.len, self.t) = (card.plan, len, t);
                    }
                }
                Kind::Splice | Kind::Prepared => {}
            }
        }
        if !self.live && self.tail > 0 {
            return (left.min(self.tail as usize), false);
        }
        (left, false)
    }

    fn take(&mut self, token: u64) -> bool {
        let taken = self.shared.offer.take(token);
        if taken {
            self.lane = 1 - self.lane;
            self.words.takes += 1;
            self.changed = true;
        }
        taken
    }

    /// Starts `plan` at full level from the lane just taken.
    fn begin(&mut self, plan: Place) {
        self.plan = plan;
        self.len = plan.length(self.info.frames);
        self.t = 0;
        self.live = true;
        self.dipping = false;
        self.tail = 0;
        self.k = self.full;
    }

    fn publish(&mut self) {
        self.words.plan = self.plan;
        self.words.live = self.live;
        self.words.clock = self.t;
        self.shared.report.store(&self.words.pack());
        self.changed = false;
    }

    fn fault(&self) -> Option<Fault> {
        let code = if self.live {
            self.shared.lanes[self.lane].fault.load(Ordering::Acquire)
        } else {
            let word = self.shared.load_fault.load(Ordering::Acquire);
            if word >> 8 == self.words.cmd {
                word & 0xff
            } else {
                0
            }
        };
        Fault::from_code(code).or_else(|| {
            let gone = self.shared.feeder_gone.load(Ordering::Acquire);
            gone.then_some(Fault::FeederGone)
        })
    }

    /// Loaded frames ahead of the clock.
    fn hand(&self) -> u64 {
        let lane = if self.live {
            self.lane
        } else if self
            .offered()
            .is_some_and(|(token, _)| kind(token) == Kind::Load)
        {
            1 - self.lane
        } else {
            return 0;
        };
        self.shared.lanes[lane].written().saturating_sub(self.t)
    }

    /// The file frame the clock is at: the one `read` plays next. While data
    /// is late or a seek is loading, it is the frame that should be playing.
    pub fn position(&self) -> u64 {
        self.plan.frame_at(self.t)
    }

    /// What the reader is doing.
    pub fn state(&self) -> State {
        if !self.live && self.tail > 0 {
            return State::Loading;
        }
        if self.t >= self.len {
            return State::Ended;
        }
        let ready = self.is_ready();
        if ready && !self.dipping {
            return State::Playing;
        }
        let fault = self.fault(); // before `hand`
        match fault {
            Some(fault) if !ready && (!self.live || self.hand() == 0) => State::Failed(fault),
            _ if self.live => State::Late,
            _ => State::Loading,
        }
    }

    /// True if the next `read` can start at once with loaded audio.
    pub fn is_ready(&self) -> bool {
        if self.live {
            let (hand, to_end) = (self.hand(), self.len - self.t);
            let sounding = self.k > 0 && hand > 0;
            return to_end > 0 && (sounding || hand >= to_end.min(2 * u64::from(self.full)));
        }
        self.offered().is_some_and(|(token, _)| match kind(token) {
            Kind::Load => self.load_ready(self.rest),
            Kind::Jump => self.quiet(self.rest),
            _ => false,
        })
    }

    /// Seconds of audio loaded ahead of the clock.
    pub fn buffered(&self) -> f64 {
        self.hand() as f64 / self.info.sample_rate
    }

    /// `buffered` as a part of the lane, 0.0 to 1.0.
    pub fn fullness(&self) -> f32 {
        (self.hand() as f32 / self.shared.lanes[0].cap() as f32).min(1.0)
    }

    /// Totals since creation.
    pub fn counters(&self) -> Counters {
        self.counters
    }

    /// Channels, sample rate and length.
    pub fn info(&self) -> Info {
        self.info
    }

    /// Moves the clock to `to`, from the next frame read.
    ///
    /// Prepared: an exact cut with no gap. Otherwise: at most 5 ms of the old
    /// sound fading out, silence, then a fade-in where the clock is by then.
    /// If the place is loaded before the next `read`, it starts exactly too.
    ///
    /// A place at the end of the file has nothing to load: the old sound fades
    /// out and the state becomes `Ended`.
    pub fn seek(&mut self, to: Place) -> Result<Seek, OutOfRange> {
        to.check(self.info.frames)?;
        let exact = match self.prepared(to) {
            Some(token) => self.take(token),
            None => false,
        };
        self.words.cmd += 1;
        self.words.seek_no = self.words.cmd;
        self.words.loop_no = 0;
        if exact {
            self.begin(to);
        } else {
            if self.live {
                self.tail = clip(self.hand(), self.k as usize) as u32;
                self.tail_t = self.t;
            }
            if self.rest {
                self.tail = 0;
            }
            self.live = false;
            self.plan = to;
            self.len = to.length(self.info.frames);
            self.t = 0;
            self.dipping = false;
        }
        self.fresh = true;
        self.publish();
        Ok(if exact { Seek::Exact } else { Seek::Loading })
    }

    /// Changes the loop without moving.
    ///
    /// Usually heard from about 100 ms after the next `fill`. Until then the
    /// old loop goes on. While a seek is loading, it applies at once.
    pub fn set_loop(&mut self, looped: Option<Loop>) -> Result<(), OutOfRange> {
        check_loop(looped, self.info.frames)?;
        self.words.cmd += 1;
        self.words.loop_no = self.words.cmd;
        self.words.looped = looped;
        if !self.live {
            self.plan = Place {
                frame: self.position(),
                looped,
            };
            self.len = self.plan.length(self.info.frames);
            self.t = 0;
        }
        self.publish();
        Ok(())
    }

    /// Asks for `at` to be loaded for a later `seek`. One place per stream:
    /// the newest request wins. Using it uses it up.
    pub fn prepare(&mut self, at: Place) -> Result<(), OutOfRange> {
        at.check(self.info.frames)?;
        self.words.prep_no += 1;
        self.words.prep = at;
        self.publish();
        Ok(())
    }

    /// True if `seek(at)` would be exact right now.
    pub fn is_prepared(&self, at: Place) -> bool {
        self.prepared(at).is_some()
    }

    fn prepared(&self, at: Place) -> Option<u64> {
        let token = self.shared.offer.peek();
        if token == NONE || kind(token) != Kind::Prepared {
            return None;
        }
        let lane = &self.shared.lanes[1 - self.lane];
        let len = at.length(self.info.frames);
        let ready = lane.card().plan == at && holds(lane, 0, u64::from(self.full), len);
        ready.then_some(token)
    }

    /// Says that the caller has stopped playing this stream for now. A seek
    /// made before the next `read` then starts without a tail of old sound.
    pub fn paused(&mut self) {
        self.rest = true;
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // The feeder, or the list in `graves`, still holds a reference. So
        // dropping ours only lowers the count.
        self.shared.reader_gone.store(true, Ordering::Release);
    }
}

/// The lane has `need` frames from time `t` on, or everything up to the end.
fn holds(lane: &Lane, t: u64, need: u64, len: u64) -> bool {
    let written = lane.written();
    written >= len || written.saturating_sub(t) >= need
}

fn silence(outs: &mut [&mut [f32]], at: usize, run: usize) {
    for out in outs {
        out[at..at + run].fill(0.0);
    }
}

/// Plays one frame at level `k`. At full level there is no multiplication.
fn put(
    lane: &Lane,
    outs: &mut [&mut [f32]],
    at: usize,
    time: u64,
    k: u32,
    full: u32,
    curve: FadeCurve,
) {
    let index = lane.index(time);
    let gain = fade::gain(k, full, curve);
    for (channel, out) in outs.iter_mut().enumerate() {
        let sample = lane.get(channel, index);
        out[at] = if k == full { sample } else { sample * gain };
    }
}
