//! The half for the audio thread.
//!
//! Two renderers share the switches and the hand-over:
//!
//! * per-frame decisions, `segment`: the level rule of `fade`;
//! * per-block decisions, `read_block`: the envelope of `envelope`.

use crate::envelope::{self, Env, Run};
use crate::fade;
use crate::place::{Loop, LoopError, OutOfRange, Place, check_loop, clip};
use crate::ring::prefetch_value;
use crate::shared::{CLOCK, Card, Kind, Lane, NO_FRAME, NONE, Shared, Words, kind, unpack_request};
use crate::source::{Fault, Info};
use crate::sync::{Arc, Mutant, Ordering, mutant};
use crate::{Decide, FadeCurve, Lanes, Play, Switch};

/// How a seek will begin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seek {
    /// The place was prepared and starts on the next frame. With per-frame
    /// decisions it starts at full level. With per-block decisions it starts
    /// as a fresh stream does.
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
    ///
    /// With per-frame decisions the clock stands still in this state. With
    /// per-block decisions it runs on, and the frames are silent.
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
    /// Blocks that were late, and not at the end or at a fault.
    ///
    /// With per-block decisions, a block of `n` frames is late when the frames
    /// loaded ahead are fewer than `min(n + F, frames left to the end or to the
    /// fault)`. This includes blocks waiting after a start or a switch.
    ///
    /// With per-frame decisions, a block is late when lateness made it play a
    /// frame silent or below full level.
    pub late_blocks: u64,
    /// Frames due before the end that were not heard, because their gain was
    /// 0 or their data was missing.
    ///
    /// With per-frame decisions the clock stands still at a fault, so nothing
    /// is due and nothing is counted there.
    pub silenced_frames: u64,
    /// Faults reached, counted once per reader.
    ///
    /// A fault at time `k` is reached at the first block of `n` frames from
    /// `t` with `t + n >= k`, if `k` lies before the end.
    pub faults: u64,
}

/// A fade-out of the old place after a switch, with per-block decisions.
#[derive(Clone, Copy)]
struct Tail {
    plan: Place,
    /// The old plan's clock.
    t: u64,
    /// Always a fade-out.
    env: Env,
}

/// What a lane holds ahead of a clock.
#[derive(Clone, Copy)]
struct View {
    /// Loaded frames from the clock on, stopped at the fault.
    have: u64,
    fault: Option<Fault>,
    /// The plan time of the first bad frame. `u64::MAX` if there is no fault.
    bad: u64,
    /// The loaded frames reach the fault.
    stops: bool,
}

impl View {
    /// The fault, if the loaded frames end at it.
    fn here(&self) -> Option<Fault> {
        self.fault.filter(|_| self.stops)
    }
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
    play: Play,
    /// The lane in use. With two lanes, the other one belongs to the feeder or
    /// is on offer.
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
    /// Per-block decisions: the envelope.
    env: Env,
    /// Per-block decisions: the old place fading out after a switch.
    btail: Option<Tail>,
    /// Per-block decisions: the fade-out is for a seek from the feeder.
    leaving: bool,
    /// A frame of this place has been heard.
    sounded: bool,
    /// One lane: the newest request from the feeder that was adopted or
    /// overruled.
    asked: u64,
    /// One lane: `Shared::holding` as last stored.
    holding: bool,
    /// A fault has been counted.
    faulted: bool,
    /// Per-frame decisions: this block played a late frame.
    block_late: bool,
    /// The last block was a normal per-block block (not a tail's), and its own
    /// view showed frames loaded past its end. Cleared at the start of every
    /// `read`. See `block_state`.
    steady: bool,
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
            play: Play::default(),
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
            env: Env::Fresh,
            btail: None,
            leaving: false,
            sounded: false,
            asked: 0,
            holding: false,
            faulted: false,
            block_late: false,
            steady: false,
        }
    }

    /// Before the first `read`.
    pub(crate) fn set_play(&mut self, play: Play) {
        self.play = play;
    }

    /// Fills one slice per channel at the file's own rate and moves the clock on.
    ///
    /// The shortest slice sets the block size. Anything beyond it, and any
    /// slice beyond the stream's channels, is filled with silence. With no
    /// slices, or slices of length 0, it does nothing.
    ///
    /// With per-block decisions, each call is one block, decided at its start.
    /// The clock advances by the block's length until the end, whether the
    /// frames were heard or not.
    pub fn read(&mut self, outs: &mut [&mut [f32]]) -> Block {
        let n = outs.iter().map(|o| o.len()).min().unwrap_or(0);
        for (channel, out) in outs.iter_mut().enumerate() {
            let used = if channel < self.info.channels { n } else { 0 };
            out[used..].fill(0.0);
        }
        let used = outs.len().min(self.info.channels);
        let outs = &mut outs[..used];
        if n == 0 {
            // Not a block: nothing changes.
            return Block {
                played: 0,
                state: self.state(),
            };
        }
        let before = self.t;
        self.steady = false;
        if self.play.lanes == Lanes::One {
            self.poll_request();
        }
        let played = match self.play.decide {
            Decide::PerFrame => self.read_frames(outs, n),
            Decide::PerBlock => self.read_block(outs, n),
        };
        // Only after copying: with one lane, the feeder may now reset it.
        self.sync_holding();
        // Only after copying: the feeder may now overwrite what was played.
        if self.changed {
            self.publish();
        } else if self.t != before {
            self.shared.report.store_one(CLOCK, self.t);
        }
        Block {
            played,
            state: self.block_state(),
        }
    }

    /// The state after a block: `state()`, without its second look at the
    /// lane when the block's own view already decides it.
    ///
    /// With `steady`, `state_block` on that view is `Playing` for a `Full` or
    /// `In` envelope: there is no tail (a tail block never sets `steady`); the
    /// clock is before the end (`have` stops at the end, and frames remain past
    /// the block); and it is not `Failed` (that needs nothing loaded at the
    /// clock). A fault the feeder marks after that view is seen by the next
    /// block, as it would be had it come just after this `read`.
    ///
    /// `steady` is also implied by a `Full` or `In` envelope after a normal
    /// block (the envelope fades out before any stop), so a mutant without it
    /// survives the tests. It stays as the local proof, not relying on the
    /// envelope's rule.
    fn block_state(&self) -> State {
        let playing = matches!(self.env, Env::Full | Env::In { .. });
        if self.steady && playing {
            // The unit tests (the random model among them) run one thread, so
            // nothing changes between the two answers there.
            #[cfg(all(test, not(loom)))]
            assert_eq!(self.state(), State::Playing, "the steady shortcut");
            State::Playing
        } else {
            self.state()
        }
    }

    // ---------- Per-frame decisions ----------

    fn read_frames(&mut self, outs: &mut [&mut [f32]], n: usize) -> usize {
        let view = self.view_now();
        self.count_fault(n, &view);
        self.block_late = false;
        let (mut done, mut played) = (0, 0);
        // Every segment is at least one frame long, so this ends.
        while done < n {
            let (run, sounded) = self.segment(outs, done, n - done);
            done += run;
            if sounded {
                played += run;
            }
        }
        if self.block_late {
            self.counters.late_blocks += 1;
        }
        played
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
        // The fault before `written`, which is then final.
        let view = if self.live {
            self.view_lane(self.lane, self.plan, self.t)
        } else {
            self.view_waiting()
        };
        let fault = view.here();
        let hand = view.have;
        let lane = &self.shared.lanes[self.lane];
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
            self.block_late = true;
            self.counters.silenced_frames += run as u64;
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
                if !leaving && fault.is_none() {
                    self.block_late = true;
                }
            }
            if k == 0 {
                self.counters.silenced_frames += 1;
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
        let due = clip(self.len - self.t, run);
        self.counters.silenced_frames += due as u64;
        self.t = self.t.saturating_add(run as u64).min(self.len);
        self.fresh = false;
        self.counters.faded_frames += run as u64;
        run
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
            && holds(&self.shared.lanes[self.spare()], self.t, need, self.len)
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
                    if self.play.switch == Switch::Cut || self.quiet(rest) {
                        if self.take(token) {
                            self.begin(card.plan);
                        }
                    } else if self.live {
                        return (left, true);
                    }
                }
                Kind::Splice if self.live && token != self.refused => {
                    if self.t < card.at {
                        return (clip(card.at - self.t, left), false);
                    }
                    let t = self.t - card.at;
                    let len = card.plan.length(self.info.frames);
                    let spare = self.spare();
                    let lane = &self.shared.lanes[spare];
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

    // ---------- Per-block decisions ----------

    fn read_block(&mut self, outs: &mut [&mut [f32]], n: usize) -> usize {
        let rest = std::mem::take(&mut self.rest);
        if let Some(tail) = self.btail {
            return self.tail_block(outs, n, tail);
        }
        self.block_offers(n, rest);
        let t = self.t;
        let left = self.len - t;
        let m = clip(left, n);
        if m == 0 {
            silence(outs, 0, n);
            return 0;
        }
        // Once per block. The fault before `written`, in `view_lane`.
        let view = if self.live {
            self.view_lane(self.lane, self.plan, t)
        } else {
            self.view_waiting()
        };
        let late = self.count_block(n, &view);
        let normal = envelope::normal(view.have, n as u64, self.full, left);
        let (env, started) = self.env.decide(t, view.have, normal, self.full);
        if started && late {
            self.counters.late_events += 1;
        }
        if !matches!(env, Env::Out { .. }) {
            self.leaving = false;
        }
        self.env = env;
        // Nothing at or beyond `t + have` is read: the envelope ends there.
        let avail = t.saturating_add(view.have);
        let (heard, faded) = self.render(outs, self.lane, t, m, env, avail);
        silence(outs, m, n - m);
        let silent = (m - heard) as u64;
        self.counters.silenced_frames += silent;
        if !self.live {
            self.counters.loading_frames += silent;
        } else if view.here().is_none() {
            self.counters.late_frames += silent;
        }
        self.counters.faded_frames += faded;
        self.t = t + m as u64;
        self.steady = view.have > m as u64;
        self.fresh = false;
        self.sounded |= heard > 0;
        heard
    }

    /// A block in which the old place fades out of its lane while the new
    /// place's clock runs, silent.
    fn tail_block(&mut self, outs: &mut [&mut [f32]], n: usize, mut tail: Tail) -> usize {
        let view = self.view_lane(self.lane, tail.plan, tail.t);
        tail.env = tail.env.shorten(tail.t, view.have);
        let avail = tail.t.saturating_add(view.have);
        let (heard, faded) = self.render(outs, self.lane, tail.t, n, tail.env, avail);
        tail.t = tail.t.saturating_add(n as u64);
        self.btail = (!tail.env.quiet(tail.t)).then_some(tail);
        let waiting = self.view_waiting();
        self.count_block(n, &waiting);
        let due = clip(self.len - self.t, n);
        self.counters.silenced_frames += due as u64;
        self.counters.loading_frames += due as u64;
        self.counters.faded_frames += faded;
        self.t += due as u64;
        heard
    }

    /// Takes an offer at the start of a block, or starts leaving for one.
    fn block_offers(&mut self, n: usize, rest: bool) {
        let Some((token, card)) = self.offered() else {
            return;
        };
        match kind(token) {
            Kind::Load => {
                if !self.live && self.take(token) {
                    self.live = true;
                }
            }
            Kind::Jump => {
                if self.play.switch == Switch::Cut || self.quiet_block(rest) {
                    if self.take(token) {
                        self.begin(card.plan);
                    }
                } else if self.live && !self.leaving {
                    let view = self.view_lane(self.lane, self.plan, self.t);
                    match self.env.leave(self.t, view.have, self.full) {
                        Some(out) => {
                            self.env = out;
                            self.leaving = true;
                        }
                        None => {
                            if self.take(token) {
                                self.begin(card.plan);
                            }
                        }
                    }
                }
            }
            Kind::Splice if self.live && token != self.refused && self.t >= card.at => {
                let t = self.t - card.at;
                if card.plan.frame_at(t) != self.plan.frame_at(self.t) {
                    self.refused = token;
                    return;
                }
                let len = card.plan.length(self.info.frames);
                // The envelope keeps no times at full gain or in silence, so the
                // clock may change under it.
                let ok = match self.env {
                    Env::Fresh | Env::Silent => true,
                    Env::Full => {
                        let view = self.view_lane(self.spare(), card.plan, t);
                        envelope::normal(view.have, n as u64, self.full, len.saturating_sub(t))
                    }
                    Env::In { .. } | Env::Out { .. } => false,
                };
                if ok && self.take(token) {
                    (self.plan, self.len, self.t) = (card.plan, len, t);
                }
            }
            Kind::Splice | Kind::Prepared => {}
        }
    }

    /// No old sound is left at this block's start that a switch would cut off.
    fn quiet_block(&self, rest: bool) -> bool {
        rest || !self.live || self.t >= self.len || self.env.quiet(self.t)
    }

    /// The fade-out of the playing place when the reader leaves it.
    fn block_tail(&self) -> Option<Tail> {
        let t = self.t;
        let view = self.view_lane(self.lane, self.plan, t);
        let env = self.env.leave(t, view.have, self.full)?;
        Some(Tail {
            plan: self.plan,
            t,
            env,
        })
    }

    /// Plays `count` frames of `env` from time `from` of lane `index`. Frames
    /// at or beyond `avail` are silent and are not read. Returns the frames
    /// heard, and those heard below full gain.
    fn render(
        &self,
        outs: &mut [&mut [f32]],
        index: usize,
        from: u64,
        count: usize,
        env: Env,
        avail: u64,
    ) -> (usize, u64) {
        let lane = &self.shared.lanes[index];
        let (mut heard, mut faded) = (0, 0);
        let mut i = 0;
        while i < count {
            let f = from.saturating_add(i as u64);
            let rest = count - i;
            let room = clip(avail.saturating_sub(f), rest);
            if room == 0 {
                silence(outs, i, rest);
                break;
            }
            // Every run is at least one frame long, so this ends.
            match env.run(f, self.full) {
                Run::Copy(len) => {
                    let len = clip(len, room);
                    let start = lane.index(f);
                    for (channel, out) in outs.iter_mut().enumerate() {
                        lane.read(channel, start, &mut out[i..i + len]);
                    }
                    heard += len;
                    i += len;
                }
                Run::Zero(len) => {
                    let len = clip(len, rest);
                    silence(outs, i, len);
                    i += len;
                }
                Run::Fade(x) => {
                    let gain = fade::shape(x, self.curve);
                    let slot = lane.index(f);
                    for (channel, out) in outs.iter_mut().enumerate() {
                        out[i] = lane.get(channel, slot) * gain;
                    }
                    heard += 1;
                    faded += 1;
                    i += 1;
                }
            }
        }
        (heard, faded)
    }

    // ---------- Counting ----------

    /// Counts a fault once, at the first block that reaches it.
    fn count_fault(&mut self, n: usize, view: &View) {
        let reached = self.t.saturating_add(n as u64) >= view.bad;
        if !self.faulted && view.fault.is_some() && view.bad < self.len && reached {
            self.faulted = true;
            self.counters.faults += 1;
        }
    }

    /// Counts a block of `n` frames from the clock. Returns whether it is late.
    fn count_block(&mut self, n: usize, view: &View) -> bool {
        self.count_fault(n, view);
        let left = self.len - self.t;
        let to_fault = view.bad.saturating_sub(self.t);
        let want = (n as u64)
            .saturating_add(u64::from(self.full))
            .min(left.min(to_fault));
        let late = view.have < want;
        if late {
            self.counters.late_blocks += 1;
        }
        late
    }

    // ---------- Lanes and offers ----------

    /// The lane that offers come in: the other one, or with one lane, the same.
    fn spare(&self) -> usize {
        match self.play.lanes {
            Lanes::Two => 1 - self.lane,
            Lanes::One => self.lane,
        }
    }

    /// The open offer, unless it is a prepared place or an outdated one.
    fn offered(&self) -> Option<(u64, Card)> {
        if self.play.lanes == Lanes::One && self.live {
            return None; // the only lane is in use, so nothing can be offered
        }
        let token = self.shared.offer.peek();
        if token == NONE || kind(token) == Kind::Prepared {
            return None;
        }
        let card = self.shared.lanes[self.spare()].card();
        (card.cmd == self.words.cmd).then_some((token, card))
    }

    /// The offered lane, if it holds the place that the reader waits for.
    fn load_lane(&self) -> Option<usize> {
        self.offered()
            .filter(|(token, _)| kind(*token) == Kind::Load)
            .map(|_| self.spare())
    }

    fn take(&mut self, token: u64) -> bool {
        let taken = self.shared.offer.take(token);
        if taken {
            if self.play.lanes == Lanes::Two {
                self.lane = 1 - self.lane;
            }
            self.words.takes += 1;
            self.changed = true;
        }
        taken
    }

    /// Starts `plan` from the lane just taken: at full level with per-frame
    /// decisions, as a fresh stream with per-block decisions.
    fn begin(&mut self, plan: Place) {
        self.plan = plan;
        self.len = plan.length(self.info.frames);
        self.t = 0;
        self.live = true;
        self.dipping = false;
        self.tail = 0;
        self.k = self.full;
        self.env = Env::Fresh;
        self.btail = None;
        self.leaving = false;
        self.sounded = false;
    }

    /// One lane: adopts a seek from the feeder, at the start of a block.
    fn poll_request(&mut self) {
        let Some(words) = self.shared.request.try_load() else {
            return; // being written: seen at the next block
        };
        let (serial, place) = unpack_request(words);
        if serial == 0 || (serial <= self.asked && !mutant(Mutant::RequestTwice)) {
            return;
        }
        self.asked = self.asked.max(serial);
        if place.check(self.info.frames).is_ok() {
            self.switch(place, false);
        }
    }

    /// One lane: a request from the feeder that is not adopted yet.
    fn request_pending(&self) -> bool {
        self.play.lanes == Lanes::One
            && match self.shared.request.try_load() {
                Some(words) => unpack_request(words).0 > self.asked,
                None => true,
            }
    }

    /// The old place still plays out of a lane after a switch.
    fn tailing(&self) -> bool {
        (!self.live && self.tail > 0) || self.btail.is_some()
    }

    /// One lane: tells the feeder whether the reader still plays out of the
    /// lane although it reports that it waits. Call before publishing a switch,
    /// and after copying.
    fn sync_holding(&mut self) {
        let want = self.play.lanes == Lanes::One && !self.live && self.tailing();
        if want != self.holding {
            self.holding = want;
            self.shared.holding.store(want, Ordering::Release);
        }
    }

    fn publish(&mut self) {
        self.words.plan = self.plan;
        self.words.live = self.live;
        self.words.clock = self.t;
        self.shared.report.store(&self.words.pack());
        self.changed = false;
    }

    // ---------- What is loaded ----------

    fn gone(&self) -> Option<Fault> {
        let gone = self.shared.feeder_gone.load(Ordering::Acquire);
        gone.then_some(Fault::FeederGone)
    }

    /// What lane `index` holds for `plan` from time `t` on.
    fn view_lane(&self, index: usize, plan: Place, t: u64) -> View {
        let lane = &self.shared.lanes[index];
        let (code, frame, time) = lane.fault_view();
        let fault = Fault::from_code(code).or_else(|| self.gone());
        // After the fault, so that `written` is final if there is one.
        let written = lane.written();
        let bad = match fault {
            None => u64::MAX,
            Some(_) if code != 0 && (frame != NO_FRAME || time != NO_FRAME) => {
                let at_frame = if frame == NO_FRAME {
                    u64::MAX
                } else {
                    plan.bad_from(frame, t)
                };
                at_frame.min(time)
            }
            Some(_) => written,
        };
        View {
            have: written.min(bad).saturating_sub(t),
            fault,
            bad,
            // Also once the clock has run past everything loaded: the fault then lies behind it.
            stops: bad <= written.max(t),
        }
    }

    /// Nothing is loaded for the place that the reader waits for, unless a
    /// lane is on offer.
    fn view_waiting(&self) -> View {
        let word = self.shared.load_fault.load(Ordering::Acquire);
        let code = if word >> 8 == self.words.cmd {
            word & 0xff
        } else {
            0
        };
        let fault = Fault::from_code(code).or_else(|| self.gone());
        View {
            have: 0,
            fault,
            bad: if fault.is_some() { self.t } else { u64::MAX },
            stops: fault.is_some(),
        }
    }

    /// What is loaded ahead of the clock, counting a lane on offer.
    fn view_now(&self) -> View {
        if self.live {
            return self.view_lane(self.lane, self.plan, self.t);
        }
        let waiting = self.view_waiting();
        match self.load_lane() {
            Some(index) => {
                let view = self.view_lane(index, self.plan, self.t);
                if view.fault.is_some() {
                    view
                } else {
                    View {
                        have: view.have,
                        bad: if waiting.fault.is_some() {
                            self.t.saturating_add(view.have)
                        } else {
                            u64::MAX
                        },
                        ..waiting
                    }
                }
            }
            None => waiting,
        }
    }

    /// Loaded frames ahead of the clock, up to a fault.
    fn hand(&self) -> u64 {
        if self.live {
            return self.view_lane(self.lane, self.plan, self.t).have;
        }
        match self.load_lane() {
            Some(index) => self.view_lane(index, self.plan, self.t).have,
            None => 0,
        }
    }

    /// The next `read` would take an open seek from the feeder at once.
    fn takes_jump(&self) -> bool {
        self.play.switch == Switch::Cut
            || match self.play.decide {
                Decide::PerFrame => self.quiet(self.rest),
                Decide::PerBlock => self.quiet_block(self.rest),
            }
    }

    /// The lane, plan and clock that the next block would play from.
    fn next_lane(&self) -> Option<(usize, Place, u64)> {
        if let Some((token, card)) = self.offered() {
            match kind(token) {
                Kind::Jump if self.takes_jump() => return Some((self.spare(), card.plan, 0)),
                Kind::Load if !self.live => return Some((self.spare(), self.plan, self.t)),
                _ => {}
            }
        }
        self.live.then_some((self.lane, self.plan, self.t))
    }

    // ---------- Public ----------

    /// The file frame the clock is at: the one `read` plays next. While data
    /// is late or a seek is loading, it is the frame that should be playing.
    pub fn position(&self) -> u64 {
        self.plan.frame_at(self.t)
    }

    /// The plan's clock: frames since the last switch, capped at the plan's
    /// length. A loop change while waiting starts it again at 0.
    ///
    /// With per-block decisions it advances by every block's length until the
    /// end, whether the frames were heard or not.
    pub fn clock(&self) -> u64 {
        self.t
    }

    /// A cache hint: prepare the memory the next `read` of up to `frames`
    /// frames will touch first.
    ///
    /// It hints, read-only, the lines of the stream's shared state, and on
    /// each channel the ring samples that a `read` of `frames` frames would
    /// copy first: from the clock's slot in the lane the reader is on, up to
    /// `frames` samples or the end of the ring's row (no wrap-around). A mixer
    /// that renders many readers in one callback calls it on the next reader
    /// while it renders the current one, so that the next reader's memory is
    /// in the cache when its turn comes.
    ///
    /// It is only a hint. It changes nothing in the reader or the stream and
    /// reads nothing back: every later `read` returns the same samples,
    /// [`Block`] and [`Counters`] whether it was called, any number of times,
    /// or never. It does not allocate, lock, make a system call, panic or
    /// wait, and its work is bounded by `frames`, clamped to a lane.
    ///
    /// * x86_64: `_mm_prefetch` with `_MM_HINT_T0`, one per 64-byte line.
    /// * aarch64: `prfm pldl1keep`, one per 64-byte line, by inline assembly,
    ///   as stable Rust has no prefetch intrinsic there.
    /// * Every other target, wasm32 among them: nothing.
    #[cfg(not(mutant_prefetch_advances))]
    pub fn prefetch(&self, frames: usize) {
        self.hint(frames);
    }

    /// A test-only mutant of `prefetch`: it moves the clock on by one frame,
    /// which `tests/prefetch.rs` must catch.
    #[cfg(mutant_prefetch_advances)]
    pub fn prefetch(&mut self, frames: usize) {
        self.t = (self.t + 1).min(self.len);
        self.hint(frames);
    }

    /// The hints of `prefetch`: the shared state, then the lane's first samples.
    fn hint(&self, frames: usize) {
        prefetch_value(&*self.shared);
        self.shared.lanes[self.lane].prefetch(self.info.channels, self.t, frames);
    }

    /// The options the stream was made with.
    pub fn play(&self) -> Play {
        self.play
    }

    /// What the reader is doing.
    pub fn state(&self) -> State {
        match self.play.decide {
            Decide::PerFrame => self.state_frames(),
            Decide::PerBlock => self.state_block(),
        }
    }

    fn state_frames(&self) -> State {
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
        let view = self.view_now();
        match view.here() {
            Some(fault) if !ready && (!self.live || view.have == 0) => State::Failed(fault),
            _ if self.live => State::Late,
            _ => State::Loading,
        }
    }

    fn state_block(&self) -> State {
        if self.btail.is_some() {
            return State::Loading;
        }
        if self.t >= self.len {
            return State::Ended;
        }
        let view = self.view_now();
        if let Some(fault) = view.here()
            && view.have == 0
        {
            return State::Failed(fault);
        }
        match self.env {
            Env::Full | Env::In { .. } => State::Playing,
            Env::Out { .. } if self.leaving => State::Playing,
            Env::Out { .. } => State::Late,
            Env::Fresh | Env::Silent => {
                if self.is_ready_for(1) {
                    State::Playing
                } else if self.sounded {
                    State::Late
                } else {
                    State::Loading
                }
            }
        }
    }

    /// True if the next `read` can start at once with loaded audio.
    ///
    /// With per-block decisions it is [`is_ready_for(1)`](Self::is_ready_for).
    pub fn is_ready(&self) -> bool {
        match self.play.decide {
            Decide::PerFrame => self.is_ready_frames(),
            Decide::PerBlock => self.is_ready_for(1),
        }
    }

    fn is_ready_frames(&self) -> bool {
        if self.live {
            let (hand, to_end) = (self.hand(), self.len - self.t);
            let sounding = self.k > 0 && hand > 0;
            return to_end > 0 && (sounding || hand >= to_end.min(2 * u64::from(self.full)));
        }
        self.offered().is_some_and(|(token, _)| match kind(token) {
            Kind::Load => self.load_ready(self.rest),
            Kind::Jump => self.takes_jump(),
            _ => false,
        })
    }

    /// True if a block of `n` frames read now would play normally. That is,
    /// the frames loaded ahead of the clock, up to a fault, are more than 0 and
    /// at least `min(n + F, frames left to the end)`, where F is the fade
    /// length.
    ///
    /// It looks at the place that the next `read` plays from: a lane on offer
    /// that it would take, or a seek from the feeder that it would adopt, which
    /// is never ready. Changes nothing.
    ///
    /// Made for per-block decisions, where it tells whether the next block
    /// plays at full gain. With per-frame decisions it only tells whether the
    /// data is there.
    pub fn is_ready_for(&self, n: usize) -> bool {
        if self.tailing() || self.request_pending() {
            return false;
        }
        let Some((index, plan, t)) = self.next_lane() else {
            return false;
        };
        let len = plan.length(self.info.frames);
        let view = self.view_lane(index, plan, t);
        envelope::normal(view.have, n as u64, self.full, len.saturating_sub(t))
    }

    /// Seconds of audio loaded ahead of the clock, up to a fault.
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
    /// With the default [`Switch::Crossfade`]:
    ///
    /// * **Prepared:** an exact cut with no gap.
    /// * **Otherwise:** at most one fade length of the old sound fading out,
    ///   silence, then the new place. With per-frame decisions it fades in
    ///   where the clock is by then. If it is loaded before the next `read`, it
    ///   starts exactly too.
    ///
    /// With [`Switch::Cut`] the old sound stops at once.
    ///
    /// With per-block decisions the new place starts as a fresh stream does:
    /// at full gain if its first block is normal, else silent until a block is
    /// normal, then fading in.
    ///
    /// With [`Lanes::One`] nothing is prepared, so this always returns
    /// [`Seek::Loading`].
    ///
    /// A place at the end of the file has nothing to load. The old sound stops
    /// or fades out, and the state becomes `Ended`.
    pub fn seek(&mut self, to: Place) -> Result<Seek, OutOfRange> {
        to.check(self.info.frames)?;
        if self.play.lanes == Lanes::One {
            // A request from the feeder made before this seek is overruled.
            if let Some(words) = self.shared.request.load() {
                self.asked = self.asked.max(unpack_request(words).0);
            }
        }
        let exact = match self.prepared(to) {
            Some(token) => self.take(token),
            None => false,
        };
        self.switch(to, exact);
        Ok(if exact { Seek::Exact } else { Seek::Loading })
    }

    /// Leaves the playing place for `to`. `exact`: the lane for `to` was just
    /// taken.
    fn switch(&mut self, to: Place, exact: bool) {
        self.words.cmd += 1;
        self.words.seek_no = self.words.cmd;
        self.words.loop_no = 0;
        if exact {
            self.begin(to);
        } else {
            let keep = self.play.switch == Switch::Crossfade && !self.rest;
            match self.play.decide {
                Decide::PerFrame => {
                    if self.live {
                        self.tail = clip(self.hand(), self.k as usize) as u32;
                        self.tail_t = self.t;
                    }
                    if !keep {
                        self.tail = 0;
                    }
                }
                Decide::PerBlock => {
                    if self.live {
                        self.btail = self.block_tail();
                    }
                    if !keep {
                        self.btail = None;
                    }
                }
            }
            self.live = false;
            self.plan = to;
            self.len = to.length(self.info.frames);
            self.t = 0;
            self.dipping = false;
            self.env = Env::Fresh;
            self.leaving = false;
            self.sounded = false;
        }
        self.fresh = true;
        // Before the report that says the reader waits.
        self.sync_holding();
        self.publish();
    }

    /// Changes the loop without moving.
    ///
    /// Usually heard from about 100 ms after the next `fill`. Until then the
    /// old loop goes on. While a seek is loading, it applies at once.
    ///
    /// With [`Lanes::One`], a loop cannot change while the reader plays. That
    /// refusal is reported as `Err(OutOfRange)` too. Use
    /// [`try_set_loop`](Self::try_set_loop) to tell the two apart.
    pub fn set_loop(&mut self, looped: Option<Loop>) -> Result<(), OutOfRange> {
        self.try_set_loop(looped).map_err(|_| OutOfRange)
    }

    /// As [`set_loop`](Self::set_loop), with the reason for a refusal.
    ///
    /// [`LoopError::Playing`]: the stream has one lane and the reader plays
    /// from it. With one lane, a loop changes only while waiting, or with a
    /// seek.
    pub fn try_set_loop(&mut self, looped: Option<Loop>) -> Result<(), LoopError> {
        check_loop(looped, self.info.frames)?;
        if self.play.lanes == Lanes::One && self.live {
            return Err(LoopError::Playing);
        }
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
    ///
    /// With [`Lanes::One`] it is accepted, but nothing is loaded.
    pub fn prepare(&mut self, at: Place) -> Result<(), OutOfRange> {
        at.check(self.info.frames)?;
        self.words.prep_no += 1;
        self.words.prep = at;
        self.publish();
        Ok(())
    }

    /// True if `seek(at)` would be exact right now. Never with [`Lanes::One`].
    pub fn is_prepared(&self, at: Place) -> bool {
        self.prepared(at).is_some()
    }

    fn prepared(&self, at: Place) -> Option<u64> {
        if self.play.lanes == Lanes::One {
            return None;
        }
        let token = self.shared.offer.peek();
        if token == NONE || kind(token) != Kind::Prepared {
            return None;
        }
        let lane = &self.shared.lanes[self.spare()];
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
