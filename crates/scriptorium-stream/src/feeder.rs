//! The loading half.
//!
//! # Why a stale report is safe
//!
//! The feeder acts on its last snapshot of the reader's report. If that is old:
//!
//! * **Clock.** Within one lane the reader's clock only grows, so an old value
//!   is too small. The feeder writes only below `clock + capacity`, so an old
//!   clock allows less, never more. A skip goes to the known clock, which the
//!   reader has reached or passed, so it never leaves a hole ahead of it.
//! * **Lane.** Ownership comes from the offer, not from the report. A clock is
//!   used only if its `takes` number matches. Until then the lane's own last
//!   known clock stands, which is again too small or right.
//! * **Commands.** An offer carries the command number it was loaded for. The
//!   reader refuses it if it has given a newer command.
//!
//! So stale news costs time, never correctness.
//!
//! # One lane
//!
//! With [`Lanes::One`](crate::Lanes::One) the feeder must reset the very lane
//! that the reader played. It does so only when all three of these hold:
//!
//! * its snapshot says the reader waits (`!live`);
//! * the snapshot's count of lanes taken equals its own;
//! * the reader does not hold the lane for a fade-out (`Shared::holding`).
//!
//! **Why the count matters.** The feeder takes in the report first and only
//! then looks at the offer (`notice_take`). A take that the snapshot predates
//! is therefore always counted, and then the counts differ.
//!
//! **Why the reset is safe.** The reader publishes "waiting" only after its
//! last copy from the lane, with Release, and the snapshot is loaded with
//! Acquire. `holding` is set before that report and cleared with Release after
//! the fade-out's last copy. So every copy from the lane happens before the
//! reset.
//!
//! A stale snapshot can only say "playing" for longer, which delays the reset.

use crate::graves::Keep;
use crate::place::{Loop, LoopError, OutOfRange, Place, check_loop, clip};
use crate::schedule::{Again, Need};
use crate::shared::{Card, Kind, NONE, Shared, Words, pack_request, token};
use crate::source::{Fault, Frames, Info, StreamError};
use crate::sync::{Arc, Mutant, Ordering, mutant};
use crate::{Decide, Lanes, Play, Switch};
use std::time::Duration;

/// Urgency of a command that is not loaded yet, in seconds.
const COMMAND: f64 = 0.05;
/// Urgency of work that can wait: half of the longest lane.
const LATER: f64 = 5.0;

#[derive(Clone, Copy, PartialEq)]
enum Stuck {
    No,
    NotYet,
    /// A fault without a known frame. A fault at a known frame does not stop
    /// the lane: loading stops at that frame instead.
    Fault,
}

/// What the feeder knows about a lane.
#[derive(Clone, Copy)]
struct LaneInfo {
    plan: Place,
    len: u64,
    /// The reader is, or will start, at this time or later.
    clock: u64,
    written: u64,
    stuck: Stuck,
}

impl LaneInfo {
    fn new(plan: Place, frames: u64, clock: u64) -> Self {
        let len = plan.length(frames);
        Self {
            plan,
            len,
            clock,
            written: clock,
            stuck: Stuck::No,
        }
    }

    /// The next time to write. Skips what the reader has already passed.
    fn next(&self) -> u64 {
        self.written.max(self.clock)
    }

    fn ahead(&self) -> u64 {
        self.written.saturating_sub(self.clock)
    }
}

/// What the spare lane is for.
#[derive(Clone, Copy, PartialEq)]
enum Goal {
    Load,
    Jump(Place),
    Splice(Option<Loop>),
    Prepared(Place),
}

#[derive(Clone, Copy)]
struct Job {
    goal: Goal,
    cmd: u64,
    at: u64,
    /// `NONE` until the lane is offered.
    token: u64,
}

/// The loading half. `Send` if `S` is.
pub struct Feeder<S: Frames> {
    shared: Keep,
    source: S,
    info: Info,
    full: u64,
    cap: u64,
    /// Frames per `fill`.
    step: usize,
    scratch: Vec<f32>,
    snap: Words,
    lanes: [LaneInfo; 2],
    /// The lane that the reader uses. Always 0 with one lane.
    main: usize,
    takes: u64,
    serial: u64,
    job: Option<Job>,
    /// With two lanes: a seek from this half that is not taken yet. With one
    /// lane: a seek sent to the reader that it has not adopted yet, as far as
    /// the feeder knows.
    seek: Option<Place>,
    want: Option<Option<Loop>>,
    prep: Option<Place>,
    seen_seek: u64,
    seen_loop: u64,
    seen_prep: u64,
    /// How far ahead the next splice is placed, in frames.
    lead: u64,
    main_last: bool,
    play: Play,
    /// Nothing at or beyond this plan time is loaded, in any lane.
    hold: Option<u64>,
    /// The lowest known bad frame of the file, and what is wrong with it.
    bad: Option<(u64, Fault)>,
    /// The lowest known bad plan time, counted in each lane's plan, and what
    /// is wrong there.
    bad_time: Option<(u64, Fault)>,
    /// One lane: the serial of the last request sent to the reader.
    requests: u64,
    /// Tests: keep the old snapshot.
    #[cfg(test)]
    pub(crate) stale: bool,
}

impl<S: Frames> Feeder<S> {
    pub(crate) fn new(shared: Arc<Shared>, source: S, info: Info, full: u32, snap: Words) -> Self {
        let cap = shared.lanes[0].cap();
        let step = source.preferred().clamp(1, cap / 4);
        Self {
            shared: Keep::new(shared),
            source,
            info,
            full: u64::from(full),
            cap: cap as u64,
            step,
            scratch: vec![0.0; step * info.channels],
            snap,
            lanes: [LaneInfo::new(snap.plan, info.frames, 0); 2],
            main: 0,
            takes: 0,
            serial: 0,
            job: None,
            seek: None,
            want: None,
            prep: None,
            seen_seek: 0,
            seen_loop: 0,
            seen_prep: 0,
            lead: 0,
            main_last: false,
            play: Play::default(),
            hold: None,
            bad: None,
            bad_time: None,
            requests: 0,
            #[cfg(test)]
            stale: false,
        }
    }

    /// Before the first `fill`.
    pub(crate) fn set_play(&mut self, play: Play) {
        self.play = play;
    }

    /// Loads at most one step: the source's preferred read or a quarter of a
    /// lane, whichever is less. Does not allocate.
    ///
    /// An error is returned once. What failed is not tried again until a new
    /// command or [`retry`](Self::retry). A failed seek, loop change or
    /// prepared place does not stop the playing one.
    ///
    /// A source may report [`StreamError::FaultAt`]. The good frames before
    /// the bad one are then loaded and played, and nothing from the bad frame
    /// on is loaded for any place until `retry`.
    ///
    /// Call again while `again` is `Now`. Polling every quarter of the buffer
    /// keeps about half of it in hand against a slow disk. Poll every 10 ms
    /// if seeks should load quickly.
    pub fn fill(&mut self) -> Result<Need, StreamError> {
        self.sync();
        self.arrange();
        if let Some((lane, _)) = self.pick() {
            self.main_last = lane == self.main;
            let result = self.load(lane);
            self.offer();
            result?;
        }
        Ok(self.measure())
    }

    /// What `fill` would do, without loading anything. Cheap.
    pub fn need(&mut self) -> Need {
        self.sync();
        self.arrange();
        self.measure()
    }

    /// Moves the reader to `to`, from this half.
    ///
    /// **With two lanes and [`Switch::Crossfade`]**, the default:
    ///
    /// 1. The old place plays until `to` is loaded.
    /// 2. The old place then fades out over at most one fade length.
    /// 3. `to` starts on its exact frame: at full level with per-frame
    ///    decisions, and as a fresh stream with per-block decisions.
    ///
    /// **With two lanes and [`Switch::Cut`]**, the old place stops at once.
    /// With per-frame decisions this happens once a fade length of `to` is
    /// loaded. With per-block decisions it happens at the reader's next block,
    /// and `to` then starts as a fresh stream does.
    ///
    /// **With [`Lanes::One`]**, `to` is sent to the reader. The reader adopts
    /// it at the start of its next block, exactly as if it had called
    /// [`Reader::seek`](crate::Reader::seek) itself, and `to` loads after that.
    /// A seek by the reader overrules a request it has not adopted yet.
    pub fn seek(&mut self, to: Place) -> Result<(), OutOfRange> {
        to.check(self.info.frames)?;
        self.sync();
        if self.one() {
            self.seek = Some(to);
            self.want = None;
            self.request(to);
            self.arrange();
            return Ok(());
        }
        self.recall_jump();
        self.seek = Some(to);
        self.want = None;
        self.arrange();
        Ok(())
    }

    /// As [`Reader::set_loop`](crate::Reader::set_loop). If a seek from this
    /// half is still loading, the loop becomes part of that seek.
    ///
    /// With [`Lanes::One`], this half can change only the loop of its own seek
    /// that the reader has not yet adopted. Otherwise it refuses, and reports
    /// the refusal as `Err(OutOfRange)`. Use
    /// [`try_set_loop`](Self::try_set_loop) to tell the two apart.
    pub fn set_loop(&mut self, looped: Option<Loop>) -> Result<(), OutOfRange> {
        self.try_set_loop(looped).map_err(|_| OutOfRange)
    }

    /// As [`set_loop`](Self::set_loop), with the reason for a refusal.
    ///
    /// [`LoopError::Playing`] comes only with [`Lanes::One`]. It means that
    /// this half has no seek of its own waiting for the reader.
    ///
    /// With one lane, the loop of a waiting seek is changed by sending the seek
    /// again. If the reader had adopted the first request just before, it
    /// starts that place again from its first frame.
    pub fn try_set_loop(&mut self, looped: Option<Loop>) -> Result<(), LoopError> {
        check_loop(looped, self.info.frames)?;
        self.sync();
        if self.one() && self.seek.is_none() {
            return Err(LoopError::Playing);
        }
        self.apply_loop(looped);
        self.arrange();
        Ok(())
    }

    /// As [`Reader::prepare`](crate::Reader::prepare). With [`Lanes::One`] it
    /// is accepted, but nothing is loaded.
    pub fn prepare(&mut self, at: Place) -> Result<(), OutOfRange> {
        at.check(self.info.frames)?;
        self.sync();
        self.prep = Some(at);
        self.arrange();
        Ok(())
    }

    /// Reports a fault that another check found: the frames from file frame
    /// `frame` on are bad.
    ///
    /// They are not played from the reader's next block on. A frame already
    /// heard cannot be taken back. Nothing from `frame` on is loaded again, for
    /// any place, until [`retry`](Self::retry).
    ///
    /// A frame lower than one already known replaces it. A higher one changes
    /// nothing.
    ///
    /// **Per-frame decisions** cannot always fade out in time when `frame`
    /// lies within frames already loaded. The sound then stops at the fault,
    /// from its current level.
    ///
    /// Errors if `frame` lies beyond the end of the file.
    pub fn fault_at(&mut self, frame: u64, fault: Fault) -> Result<(), OutOfRange> {
        if frame > self.info.frames {
            return Err(OutOfRange);
        }
        self.record_fault(frame, fault);
        Ok(())
    }

    /// Reports a fault at a time: nothing from plan time `clock` on is
    /// played.
    ///
    /// Plan time counts as for [`hold`](Self::hold): for the place that the
    /// reader plays or waits for, it is [`Reader::clock`](crate::Reader::clock).
    /// Unlike [`fault_at`](Self::fault_at), which names a frame of the file and
    /// so every later pass of a loop that reaches it, this names one moment:
    /// in a loop, frames before it in the same pass still play, and the
    /// frames at the same place in earlier passes are not touched.
    ///
    /// Otherwise it acts as `fault_at` does. The reader fades out before the
    /// fault where it can, and plays nothing from it on, even frames already
    /// loaded. Nothing from it on is loaded. A lower time replaces a higher
    /// one. [`retry`](Self::retry) forgets it.
    pub fn fault_at_clock(&mut self, clock: u64, fault: Fault) {
        if self.bad_time.is_some_and(|(known, _)| known <= clock) {
            return;
        }
        self.bad_time = Some((clock, fault));
        let count = self.lane_count();
        for lane in &self.shared.lanes[..count] {
            lane.mark_fault_time(clock, fault.code());
        }
    }

    /// Loads nothing at or beyond plan time `until`. `None` removes the limit.
    /// For tests and rationed loading.
    ///
    /// Plan time is counted for each place loaded:
    ///
    /// * for the place that the reader plays or waits for, it is
    ///   [`Reader::clock`](crate::Reader::clock);
    /// * for a seek or a prepared place, it counts from 0 at that place's
    ///   first frame.
    ///
    /// With a source whose `preferred` is 1, a test can call `fill` until
    /// `again` is no longer `Now`. Each lane is then loaded up to exactly
    /// whichever of these comes first:
    ///
    /// * `until`;
    /// * a fault;
    /// * the end;
    /// * one lane ahead of the reader's last reported clock.
    pub fn hold(&mut self, until: Option<u64>) {
        self.hold = until;
    }

    /// Tries again after an error. This also forgets faults at known frames
    /// and times.
    pub fn retry(&mut self) {
        self.bad = None;
        self.bad_time = None;
        self.shared.load_fault.store(0, Ordering::Release);
        let count = self.lane_count();
        for (lane, shared) in self.lanes.iter_mut().zip(&self.shared.lanes).take(count) {
            lane.stuck = Stuck::No;
            shared.clear_fault();
        }
    }

    /// Tries again after "not yet". `source_mut` does this too.
    pub fn wake(&mut self) {
        for lane in &mut self.lanes {
            if lane.stuck == Stuck::NotYet {
                lane.stuck = Stuck::No;
            }
        }
    }

    /// The source, for example to add bytes that have arrived.
    pub fn source_mut(&mut self) -> &mut S {
        self.wake();
        &mut self.source
    }

    /// Tests: the token on offer.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn peek_offer(&self) -> u64 {
        self.shared.offer.peek()
    }

    /// True once the reader is dropped. Drop the feeder then.
    pub fn reader_gone(&self) -> bool {
        self.shared.reader_gone.load(Ordering::Acquire)
    }

    /// Channels, sample rate and length.
    pub fn info(&self) -> Info {
        self.info
    }

    /// The options the stream was made with.
    pub fn play(&self) -> Play {
        self.play
    }

    // ---------- Lanes ----------

    fn one(&self) -> bool {
        self.play.lanes == Lanes::One
    }

    fn lane_count(&self) -> usize {
        if self.one() { 1 } else { 2 }
    }

    /// The lane that jobs load into: the other one, or with one lane, the same.
    fn spare(&self) -> usize {
        if self.one() { self.main } else { 1 - self.main }
    }

    // ---------- Following the reader ----------

    /// Takes in what the reader has reported and taken.
    fn sync(&mut self) {
        // The report first, then the offer: a take that came before a reported
        // command is then always noticed before that command.
        if let Some(words) = self.snapshot() {
            self.snap = Words::unpack(words);
        }
        self.notice_take();
        let snap = self.snap;
        if snap.seek_no > self.seen_seek {
            self.seen_seek = snap.seek_no;
            self.seek = None;
            self.want = None;
        }
        if snap.loop_no > self.seen_loop {
            self.seen_loop = snap.loop_no;
            self.apply_loop(snap.looped);
        }
        if snap.prep_no > self.seen_prep {
            self.seen_prep = snap.prep_no;
            self.prep = Some(snap.prep);
        }
        if snap.takes == self.takes && snap.live {
            let main = &mut self.lanes[self.main];
            main.clock = main.clock.max(snap.clock);
        }
        let main_clock = self.lanes[self.main].clock;
        if let Some(job) = self.job {
            let clock = match job.goal {
                Goal::Load if job.cmd == snap.cmd && !self.live() => snap.clock,
                Goal::Splice(_) => main_clock.saturating_sub(job.at),
                _ => 0,
            };
            let index = self.spare();
            let spare = &mut self.lanes[index];
            spare.clock = spare.clock.max(clock);
        }
    }

    fn snapshot(&self) -> Option<[u64; crate::shared::WORDS]> {
        #[cfg(test)]
        if self.stale {
            return None;
        }
        self.shared.report.load()
    }

    /// The reader is playing the main lane, as far as the feeder knows.
    fn live(&self) -> bool {
        self.snap.takes != self.takes || self.snap.live
    }

    /// If the reader took the offer, the lanes change places. With one lane,
    /// the reader now plays the lane that was offered, which is the main one.
    fn notice_take(&mut self) {
        let Some(job) = self.job else { return };
        if job.token == NONE || self.shared.offer.peek() == job.token {
            return;
        }
        self.job = None;
        if !self.one() {
            self.main = 1 - self.main;
        }
        self.takes += 1;
        // Clear a request only if it is the one that was taken.
        match job.goal {
            Goal::Jump(p) if self.seek == Some(p) => self.seek = None,
            Goal::Splice(l) if self.want == Some(l) => self.want = None,
            Goal::Prepared(p) if self.prep == Some(p) => self.prep = None,
            _ => {}
        }
    }

    /// Ends the job. Afterwards the spare lane is the feeder's to write, as
    /// far as offers go. With one lane, see `may_reset` as well.
    fn recall(&mut self) {
        if let Some(job) = self.job {
            if job.token != NONE && !self.shared.offer.withdraw(job.token) {
                self.notice_take();
            }
            self.job = None;
        }
    }

    /// Settles whether a seek from this half has been taken.
    fn recall_jump(&mut self) {
        if matches!(
            self.job,
            Some(Job {
                goal: Goal::Jump(_),
                ..
            })
        ) {
            self.recall();
        }
    }

    fn apply_loop(&mut self, looped: Option<Loop>) {
        if self.one() {
            // No splice without a second lane. The reader applies a loop change
            // itself while it waits, and refuses one while it plays. Only a
            // request that the reader has not adopted yet can still change.
            if let Some(place) = &mut self.seek {
                place.looped = looped;
                let place = *place;
                self.request(place);
            }
            return;
        }
        self.recall_jump();
        if let Some(place) = &mut self.seek {
            place.looped = looped;
        } else {
            self.want = Some(looped);
            self.lead = (self.info.sample_rate / 10.0) as u64;
        }
    }

    /// One lane: sends a seek for the reader to adopt at its next block. A new
    /// serial number replaces any request not adopted yet.
    fn request(&mut self, place: Place) {
        self.requests += 1;
        self.shared
            .request
            .store(&pack_request(self.requests, place));
    }

    // ---------- Faults at known frames ----------

    /// Frames from file frame `frame` on are bad. Lowers the known fault, and
    /// marks every lane. Lanes reset later are marked in `begin`.
    fn record_fault(&mut self, frame: u64, fault: Fault) {
        if self.bad.is_some_and(|(known, _)| known <= frame) {
            return;
        }
        self.bad = Some((frame, fault));
        let count = self.lane_count();
        for lane in &self.shared.lanes[..count] {
            lane.mark_fault(frame, fault.code());
        }
    }

    /// The first plan time from `next` on that must not be loaded: a hold, a
    /// known bad frame or a known bad time.
    fn limit(&self, lane: &LaneInfo, next: u64) -> u64 {
        let held = self.hold.unwrap_or(u64::MAX);
        let bad = self
            .bad
            .map_or(u64::MAX, |(frame, _)| lane.plan.bad_from(frame, next));
        let bad_time = self.bad_time.map_or(u64::MAX, |(time, _)| time);
        held.min(bad).min(bad_time)
    }

    /// The lane's next frame to load is bad, so nothing more can be loaded.
    fn stopped(&self, index: usize) -> bool {
        let lane = &self.lanes[index];
        let next = lane.next();
        self.bad
            .is_some_and(|(frame, _)| lane.plan.bad_from(frame, next) <= next)
            || self.bad_time.is_some_and(|(time, _)| time <= next)
    }

    // ---------- The spare lane ----------

    fn goal(&mut self) -> Option<Goal> {
        if let Some(place) = self.seek {
            return Some(Goal::Jump(place));
        }
        if !self.live() {
            if self.snap.clock < self.snap.plan.length(self.info.frames) {
                return Some(Goal::Load);
            }
        } else if let Some(looped) = self.want {
            let main = &self.lanes[self.main];
            if main.plan.looped != looped && main.clock < main.len {
                return Some(Goal::Splice(looped));
            }
            self.want = None; // already so, or the file has ended
        }
        self.prep
            .filter(|p| p.frame < self.info.frames)
            .map(Goal::Prepared)
    }

    /// Makes sure that the spare lane works on the right thing.
    fn arrange(&mut self) {
        if self.one() {
            self.arrange_one();
            return;
        }
        let mut goal = self.goal();
        if let Some(job) = self.job {
            let current = job.cmd == self.snap.cmd || matches!(job.goal, Goal::Prepared(_));
            if goal == Some(job.goal) && current {
                if !self.missed(&job) {
                    self.offer();
                    return;
                }
                self.lead = self.lead.saturating_mul(2);
            }
            self.recall();
            goal = self.goal();
        }
        if let Some(goal) = goal {
            self.begin(goal);
            self.offer();
        }
    }

    /// One lane: the only job is loading the place that the reader waits for,
    /// into the only lane, once the reader has let go of it.
    fn arrange_one(&mut self) {
        if let Some(job) = self.job {
            if job.goal == Goal::Load && job.cmd == self.snap.cmd && !self.live() {
                self.offer();
                return;
            }
            self.recall();
        }
        let snap = self.snap;
        let left = snap.clock < snap.plan.length(self.info.frames);
        if left && self.may_reset() {
            self.begin(Goal::Load);
            self.offer();
        }
    }

    /// One lane: the reader has let go of the lane, so the feeder may reset it.
    /// Call after `sync`, so that the holding flag is read after the snapshot.
    fn may_reset(&self) -> bool {
        let snap = &self.snap;
        let counted = snap.takes == self.takes || mutant(Mutant::ResetWithoutRelease);
        let released = !snap.live && counted;
        let tail = self.shared.holding.load(Ordering::Acquire) && !mutant(Mutant::ResetDuringTail);
        released && !tail
    }

    /// The reader has passed a splice, and the two plans no longer agree.
    fn missed(&self, job: &Job) -> bool {
        let (main, spare) = (&self.lanes[self.main], &self.lanes[self.spare()]);
        matches!(job.goal, Goal::Splice(_))
            && main.clock > job.at
            && spare.plan.frame_at(main.clock - job.at) != main.plan.frame_at(main.clock)
    }

    fn begin(&mut self, goal: Goal) {
        let main = self.lanes[self.main];
        let (plan, clock, at) = match goal {
            Goal::Load => (self.snap.plan, self.snap.clock, 0),
            Goal::Jump(place) | Goal::Prepared(place) => (place, 0, 0),
            Goal::Splice(looped) => {
                let left = main.len - main.clock;
                let at = main.clock + self.lead.min(self.cap / 2).min(left / 2);
                (
                    Place {
                        frame: main.plan.frame_at(at),
                        looped,
                    },
                    0,
                    at,
                )
            }
        };
        let spare = self.spare();
        let cmd = self.snap.cmd;
        self.lanes[spare] = LaneInfo::new(plan, self.info.frames, clock);
        let shared = &self.shared.lanes[spare];
        shared.reset(&Card { plan, cmd, at }, clock);
        if let Some((frame, fault)) = self.bad {
            shared.mark_fault(frame, fault.code());
        }
        if let Some((time, fault)) = self.bad_time {
            shared.mark_fault_time(time, fault.code());
        }
        self.job = Some(Job {
            goal,
            cmd,
            at,
            token: NONE,
        });
    }

    /// The lane goes on offer at once, with no frames loaded: the place that a
    /// per-block reader waits for, and a cut with per-block decisions.
    fn early(&self, goal: Goal) -> bool {
        self.play.decide == Decide::PerBlock
            && match goal {
                Goal::Load => true,
                Goal::Jump(_) => self.play.switch == Switch::Cut,
                Goal::Splice(_) | Goal::Prepared(_) => false,
            }
    }

    /// Offers the spare lane once any of these holds:
    ///
    /// * it holds a fade length;
    /// * it holds everything up to the end of the file;
    /// * it holds everything up to a fault at a known frame;
    /// * `early` says the lane goes on offer at once.
    fn offer(&mut self) {
        let Some(job) = self.job else { return };
        if job.token != NONE {
            return;
        }
        let spare = self.spare();
        let lane = &self.lanes[spare];
        let ready = self.early(job.goal)
            || lane.ahead() >= self.full
            || lane.written >= lane.len
            || self.stopped(spare);
        if !ready {
            return;
        }
        let kind = match job.goal {
            Goal::Load => Kind::Load,
            Goal::Jump(_) => Kind::Jump,
            Goal::Splice(_) => Kind::Splice,
            Goal::Prepared(_) => Kind::Prepared,
        };
        self.serial += 1;
        let token = token(self.serial, kind);
        if let Some(job) = &mut self.job {
            job.token = token;
        }
        self.shared.offer.put(token);
    }

    // ---------- Loading ----------

    /// Frames that the next step would load, and the room there is for them.
    fn next_step(&self, index: usize) -> (u64, u64) {
        let lane = &self.lanes[index];
        let next = lane.next();
        let end = lane.len.min(self.limit(lane, next));
        let want = end.saturating_sub(next).min(self.step as u64);
        // P1: the feeder writes only below the reported clock plus a lane.
        let room = (lane.clock + self.cap).saturating_sub(next);
        (want, room + u64::from(mutant(Mutant::RoomPastClock)))
    }

    fn has_work(&self, lane: usize) -> bool {
        let (want, room) = self.next_step(lane);
        self.lanes[lane].stuck == Stuck::No && want > 0 && room >= want
    }

    fn seconds(&self, frames: u64) -> f64 {
        frames as f64 / self.info.sample_rate
    }

    /// The lane to load next, and how urgent that is.
    fn pick(&self) -> Option<(usize, f64)> {
        let (main, spare) = (self.main, self.spare());
        let side = self.job.is_some() && self.has_work(spare);
        let waiting = self.job.filter(|j| !matches!(j.goal, Goal::Prepared(_)));
        if !self.live() {
            let ahead = self.seconds(self.lanes[spare].ahead());
            return side.then_some((spare, if waiting.is_some() { ahead } else { LATER }));
        }
        let ahead = self.lanes[main].ahead();
        let command = side && waiting.is_some_and(|j| j.token == NONE);
        let main_first = if command {
            // Take turns when the playing lane is low, so that neither starves.
            ahead < self.cap / 4 && !self.main_last
        } else {
            ahead < self.cap / 2
        };
        let lane = match (self.has_work(main), side) {
            (false, false) => return None,
            (true, false) => main,
            (false, true) => spare,
            (true, true) => {
                if main_first {
                    main
                } else {
                    spare
                }
            }
        };
        let urgency = if command && !self.has_work(main) {
            COMMAND
        } else if command {
            self.seconds(ahead).min(COMMAND)
        } else if lane == main {
            self.seconds(ahead)
        } else {
            LATER
        };
        Some((lane, urgency))
    }

    fn measure(&self) -> Need {
        let main = &self.lanes[self.main];
        let live = self.live();
        let ahead = if live { main.ahead() } else { 0 };
        let buffered = self.seconds(ahead);
        let picked = self.pick();
        let (want, room) = self.next_step(self.main);
        let spare_stuck = self.job.is_some() && self.lanes[self.spare()].stuck == Stuck::NotYet;
        // One lane: the reader waits, but has not let go of the lane yet.
        let releasing = self.one()
            && !live
            && self.job.is_none()
            && self.snap.clock < self.snap.plan.length(self.info.frames);
        let again = if picked.is_some() {
            Again::Now
        } else if live && main.stuck == Stuck::No && want > room {
            Again::After(Duration::from_secs_f64(self.seconds(want - room)))
        } else if spare_stuck || (live && main.stuck == Stuck::NotYet) {
            Again::NotYet
        } else if releasing {
            Again::After(Duration::from_secs_f64(self.seconds(self.full)))
        } else {
            Again::Idle
        };
        Need {
            buffered,
            fullness: (ahead as f32 / self.cap as f32).min(1.0),
            urgency: picked.map_or(buffered, |(_, urgency)| urgency),
            again,
        }
    }

    /// Loads one step into a lane.
    fn load(&mut self, index: usize) -> Result<(), StreamError> {
        let lane = self.lanes[index];
        let time = lane.next();
        let want = self.next_step(index).0 as usize;
        let (mut done, result) = self.gather(lane.plan, time, want);
        if let Err(StreamError::FaultAt { frame, .. }) = &result {
            // Nothing at or after the first bad frame is published, even if an
            // earlier pass of a loop read it before the fault was known.
            let bad = lane.plan.bad_from(*frame, time);
            done = clip(bad.saturating_sub(time), done);
        }
        if done > 0 {
            let shared = &self.shared.lanes[index];
            for (channel, samples) in self.scratch.chunks(self.step).enumerate() {
                shared.write(channel, time, &samples[..done]);
            }
            let written = time + done as u64;
            self.lanes[index].written = written;
            shared.publish(written);
        }
        match result {
            Ok(()) => Ok(()),
            Err(StreamError::NotYet) => {
                self.lanes[index].stuck = Stuck::NotYet;
                Ok(())
            }
            Err(StreamError::FaultAt { frame, fault }) => {
                // After `written`: a reader that sees the fault sees the final
                // `written` too. Loading stops at the frame through `limit`.
                self.record_fault(frame, fault);
                Err(StreamError::FaultAt { frame, fault })
            }
            Err(e) => {
                self.lanes[index].stuck = Stuck::Fault;
                let code = Fault::from_error(&e).code();
                self.shared.lanes[index]
                    .fault
                    .store(code, Ordering::Release);
                if let Some(Job {
                    goal: Goal::Load,
                    cmd,
                    ..
                }) = self.job
                    && index == self.spare()
                {
                    self.shared
                        .load_fault
                        .store(cmd << 8 | code, Ordering::Release);
                }
                Err(e)
            }
        }
    }

    /// Collects `want` frames of `plan` from `time` on in `scratch`, round the
    /// loop as often as needed. Returns how many are good.
    ///
    /// With [`StreamError::FaultAt`], the frames of the failed read before the
    /// bad frame count as good.
    fn gather(&mut self, plan: Place, time: u64, want: usize) -> (usize, Result<(), StreamError>) {
        let mut done = 0;
        while done < want {
            let now = time + done as u64;
            let frame = plan.frame_at(now);
            let mut run = want - done;
            if let Some(l) = plan.looped.filter(|l| frame < l.end()) {
                run = clip(l.end() - frame, run);
                let round = l.end() - l.start();
                // One whole pass is here already: copy it.
                if round <= done as u64 && plan.frame_at(now - round) == frame {
                    let from = done - round as usize;
                    for samples in self.scratch.chunks_mut(self.step) {
                        samples.copy_within(from..from + run, done);
                    }
                    done += run;
                    continue;
                }
            }
            let mut parts: [&mut [f32]; 8] = Default::default();
            for (part, samples) in parts.iter_mut().zip(self.scratch.chunks_mut(self.step)) {
                *part = &mut samples[done..done + run];
            }
            if let Err(e) = self.source.read(frame, &mut parts[..self.info.channels]) {
                // Within one read the frames are consecutive, so the good ones
                // are those before the bad frame.
                let good = match &e {
                    StreamError::FaultAt { frame: bad, .. } => clip(bad.saturating_sub(frame), run),
                    _ => 0,
                };
                return (done + good, Err(e));
            }
            done += run;
        }
        (done, Ok(()))
    }
}

impl<S: Frames> Drop for Feeder<S> {
    fn drop(&mut self) {
        // What is loaded can still be played. `Keep` then parts with the memory.
        self.shared.feeder_gone.store(true, Ordering::Release);
    }
}
