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

use crate::graves::Keep;
use crate::place::{Loop, OutOfRange, Place, check_loop, clip};
use crate::schedule::{Again, Need};
use crate::shared::{Card, Kind, NONE, Shared, Words, token};
use crate::source::{Fault, Frames, Info, StreamError};
use crate::sync::{Arc, Ordering};
use std::time::Duration;

/// Urgency of a command that is not loaded yet, in seconds.
const COMMAND: f64 = 0.05;
/// Urgency of work that can wait: half of the longest lane.
const LATER: f64 = 5.0;

#[derive(Clone, Copy, PartialEq)]
enum Stuck {
    No,
    NotYet,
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
    /// The lane that the reader uses.
    main: usize,
    takes: u64,
    serial: u64,
    job: Option<Job>,
    seek: Option<Place>,
    want: Option<Option<Loop>>,
    prep: Option<Place>,
    seen_seek: u64,
    seen_loop: u64,
    seen_prep: u64,
    /// How far ahead the next splice is placed, in frames.
    lead: u64,
    main_last: bool,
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
            #[cfg(test)]
            stale: false,
        }
    }

    /// Loads at most one step: the source's preferred read or a quarter of a
    /// lane, whichever is less. Does not allocate.
    ///
    /// An error is returned once. What failed is not tried again until a new
    /// command or [`retry`](Self::retry). A failed seek, loop change or
    /// prepared place does not stop the playing one.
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

    /// The old place plays until `to` is loaded, then fades out over 5 ms.
    /// Then `to` starts on its exact frame, at full level.
    pub fn seek(&mut self, to: Place) -> Result<(), OutOfRange> {
        to.check(self.info.frames)?;
        self.sync();
        self.recall_jump();
        self.seek = Some(to);
        self.want = None;
        self.arrange();
        Ok(())
    }

    /// As [`Reader::set_loop`](crate::Reader::set_loop). If a seek from this
    /// half is still loading, the loop becomes part of that seek.
    pub fn set_loop(&mut self, looped: Option<Loop>) -> Result<(), OutOfRange> {
        check_loop(looped, self.info.frames)?;
        self.sync();
        self.apply_loop(looped);
        self.arrange();
        Ok(())
    }

    /// As [`Reader::prepare`](crate::Reader::prepare).
    pub fn prepare(&mut self, at: Place) -> Result<(), OutOfRange> {
        at.check(self.info.frames)?;
        self.sync();
        self.prep = Some(at);
        self.arrange();
        Ok(())
    }

    /// Tries again after an error.
    pub fn retry(&mut self) {
        self.shared.load_fault.store(0, Ordering::Release);
        for (lane, shared) in self.lanes.iter_mut().zip(&self.shared.lanes) {
            lane.stuck = Stuck::No;
            shared.fault.store(0, Ordering::Release);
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
            let spare = &mut self.lanes[1 - self.main];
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

    /// If the reader took the offer, the lanes change places.
    fn notice_take(&mut self) {
        let Some(job) = self.job else { return };
        if job.token == NONE || self.shared.offer.peek() == job.token {
            return;
        }
        self.job = None;
        self.main = 1 - self.main;
        self.takes += 1;
        // Clear a request only if it is the one that was taken.
        match job.goal {
            Goal::Jump(p) if self.seek == Some(p) => self.seek = None,
            Goal::Splice(l) if self.want == Some(l) => self.want = None,
            Goal::Prepared(p) if self.prep == Some(p) => self.prep = None,
            _ => {}
        }
    }

    /// Ends the job. Afterwards the spare lane is the feeder's to write.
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
        self.recall_jump();
        if let Some(place) = &mut self.seek {
            place.looped = looped;
        } else {
            self.want = Some(looped);
            self.lead = (self.info.sample_rate / 10.0) as u64;
        }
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

    /// The reader has passed a splice, and the two plans no longer agree.
    fn missed(&self, job: &Job) -> bool {
        let (main, spare) = (&self.lanes[self.main], &self.lanes[1 - self.main]);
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
        let spare = 1 - self.main;
        let cmd = self.snap.cmd;
        self.lanes[spare] = LaneInfo::new(plan, self.info.frames, clock);
        self.shared.lanes[spare].reset(&Card { plan, cmd, at }, clock);
        self.job = Some(Job {
            goal,
            cmd,
            at,
            token: NONE,
        });
    }

    /// Offers the spare lane once it holds a fade length, or everything up to
    /// the end of the file.
    fn offer(&mut self) {
        let Some(job) = &mut self.job else { return };
        let lane = &self.lanes[1 - self.main];
        if job.token != NONE || (lane.ahead() < self.full && lane.written < lane.len) {
            return;
        }
        let kind = match job.goal {
            Goal::Load => Kind::Load,
            Goal::Jump(_) => Kind::Jump,
            Goal::Splice(_) => Kind::Splice,
            Goal::Prepared(_) => Kind::Prepared,
        };
        self.serial += 1;
        job.token = token(self.serial, kind);
        self.shared.offer.put(job.token);
    }

    // ---------- Loading ----------

    /// Frames that the next step would load, and the room there is for them.
    fn next_step(&self, lane: usize) -> (u64, u64) {
        let lane = &self.lanes[lane];
        let want = lane.len.saturating_sub(lane.next()).min(self.step as u64);
        (want, (lane.clock + self.cap).saturating_sub(lane.next()))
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
        let (main, spare) = (self.main, 1 - self.main);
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
        let spare_stuck = self.job.is_some() && self.lanes[1 - self.main].stuck == Stuck::NotYet;
        let again = if picked.is_some() {
            Again::Now
        } else if live && main.stuck == Stuck::No && want > room {
            Again::After(Duration::from_secs_f64(self.seconds(want - room)))
        } else if spare_stuck || (live && main.stuck == Stuck::NotYet) {
            Again::NotYet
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
        let time = self.lanes[index].next();
        let want = self.next_step(index).0 as usize;
        let (done, result) = self.gather(self.lanes[index].plan, time, want);
        let shared = &self.shared.lanes[index];
        if done > 0 {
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
            Err(e) => {
                self.lanes[index].stuck = Stuck::Fault;
                let code = Fault::from_error(&e).code();
                shared.fault.store(code, Ordering::Release);
                if let Some(Job {
                    goal: Goal::Load,
                    cmd,
                    ..
                }) = self.job
                    && index != self.main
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
                return (done, Err(e));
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
