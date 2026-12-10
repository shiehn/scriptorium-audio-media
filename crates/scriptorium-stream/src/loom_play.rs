//! Loom models for the options of `Play`: what changes between the two halves
//! with one lane, faults at known frames, and the feeder's requests.
//!
//! Run them with:
//!
//! ```text
//! RUSTFLAGS="--cfg loom" cargo test -p scriptorium-stream --release loom_play
//! ```
//!
//! # Why the models take turns
//!
//! The mutant under test lives in a global, `sync::ACTIVE`, shared with the
//! models in `loom_tests`. Every model in both modules takes `sync::MODELS`
//! for its whole run, so they take turns even when the test harness runs them
//! on several threads.
//!
//! # How each model is run
//!
//! * **Two variants.** Every model runs twice: once as it is, and once with
//!   `loom::thread::yield_now()` right after the last spawn. Both must pass.
//!   A mutant must be caught by at least one of the two.
//! * **More than a handful of orderings.** Every passing variant counts the
//!   executions loom explored. It fails if there are fewer than `ORDERINGS`.
//! * **The preemption bound.** `LOOM_MAX_PREEMPTIONS` overrides it. Without
//!   it:
//!   * the one-lane models use 1, and each of their mutants needs at most one
//!     preemption (see each model);
//!   * the release model uses 2, because its race touches only the offer, so
//!     the higher bound stays cheap;
//!   * the fault models use 2, as before.
//!
//! # Only the race runs in parallel
//!
//! Loom's cost grows with every atomic operation that two threads can
//! interleave. It also grows with every Relaxed load that can see an older
//! store. Preemption bounds do not limit that second kind of branching.
//!
//! The feeder's snapshot of the report is 15 such loads, with up to four
//! tries. Most of the reader's blocks leave the report alone, or change one
//! word. The block that takes a lane, however, rewrites all 15 words. A
//! snapshot that races that block can see any mix of old and new words, in
//! each try. That is tens of billions of executions. So no model lets a fill
//! race a block that takes a lane. The release model races the take itself
//! instead (see `release`).
//!
//! So each one-lane model runs only the step that matters in parallel:
//!
//! * one block, or the take, on the reader's side;
//! * one call, or two fills, on the feeder's side.
//!
//! Everything before that step runs on the main thread before the spawns.
//! Everything after it runs on the main thread after the joins. Both of those
//! parts run in a single order, but they still check every rule.
//!
//! # What the samples tell
//!
//! The source gives file frame `f` the value `f + 1`, so silence (`+0.0`)
//! never looks like a frame. Every model reads blocks of one frame, with no
//! loop. So a heard sample must equal `reader.position()` after the read,
//! unless the reader is playing an old place out of the lane.
//!
//! # How a failure is reported
//!
//! Threads never panic on a broken rule. They return what they saw. The main
//! thread then:
//!
//! 1. joins both threads;
//! 2. makes its checks;
//! 3. drops the reader, then the feeder;
//! 4. asserts that the list of problems is empty.
//!
//! In this order, the feeder's last reference parts with the shared memory
//! inside the same execution. So the global list in `graves` never keeps a
//! loom object from an earlier run.

use crate::feeder::Feeder;
use crate::reader::Reader;
use crate::shared::{Lane, NO_FRAME, NONE, Shared, Words};
use crate::source::{Fault, Frames, Info, StreamError};
use crate::sync::{ACTIVE, Arc, MODELS, Mutant};
use crate::{Decide, FadeCurve, Lanes, Place, Play, Switch};
use loom::thread;
use std::panic::{self, AssertUnwindSafe};
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicUsize, Ordering as StdOrdering};

// ---------- The stream under test ----------

/// Frames in the file.
const FRAMES: u64 = 8;
/// Frames per lane. Two frames per `fill`, as `step` is at most a quarter.
const CAP: usize = 8;
/// The fade length.
const FULL: u32 = 1;
/// The place that the switches go to.
const B: Place = Place {
    frame: 4,
    looped: None,
};

/// The preemption bound of the one-lane models.
const ONE_LANE_BOUND: usize = 1;
/// The preemption bound of the release model. Its race touches one word.
const RELEASE_BOUND: usize = 2;
/// The preemption bound of the fault models.
const FAULT_BOUND: usize = 2;
/// The fewest executions a passing variant must explore.
const ORDERINGS: usize = 10;

/// The sample of file frame `frame`. Never 0.
fn value(frame: u64) -> f32 {
    (frame + 1) as f32
}

fn info() -> Info {
    Info {
        channels: 1,
        sample_rate: 1_000.0,
        frames: FRAMES,
    }
}

/// Every frame is available, and carries its own number.
struct Ramp;

impl Frames for Ramp {
    fn info(&self) -> Info {
        info()
    }

    fn preferred(&self) -> usize {
        2
    }

    fn read(&mut self, frame: u64, outs: &mut [&mut [f32]]) -> Result<(), StreamError> {
        for out in outs.iter_mut() {
            for (i, sample) in out.iter_mut().enumerate() {
                *sample = value(frame + i as u64);
            }
        }
        Ok(())
    }
}

struct Pair {
    reader: Reader,
    feeder: Feeder<Ramp>,
    /// A look at the shared part. Dropped before the feeder.
    probe: Arc<Shared>,
}

/// A stream with one lane, made as `stream_in` makes it.
fn pair(play: Play) -> Pair {
    let shared = Arc::new(Shared::one(1, CAP));
    let words = Words {
        plan: Place::default(),
        ..Words::default()
    };
    shared.report.store(&words.pack());
    let mut reader = Reader::new(Arc::clone(&shared), info(), FULL, FadeCurve::Linear, words);
    reader.set_play(play);
    let probe = Arc::clone(&shared);
    let mut feeder = Feeder::new(shared, Ramp, info(), FULL, words);
    feeder.set_play(play);
    Pair {
        reader,
        feeder,
        probe,
    }
}

fn one_lane(switch: Switch) -> Play {
    Play::default()
        .decide(Decide::PerBlock)
        .switch(switch)
        .lanes(Lanes::One)
}

/// Reads one frame. Returns what was written, NaN if nothing was.
fn read_one(reader: &mut Reader) -> f32 {
    let mut out = [f32::NAN];
    reader.read(&mut [&mut out[..]]);
    out[0]
}

/// A heard sample is the frame just before the clock.
fn on_clock(reader: &Reader, heard: f32, problems: &mut Vec<String>) {
    let position = reader.position();
    if heard != 0.0 && heard != position as f32 {
        problems.push(format!("heard {heard} with the clock at frame {position}"));
    }
}

/// Reads one frame on the main thread and checks it against the clock.
fn read_checked(reader: &mut Reader, problems: &mut Vec<String>) {
    let heard = read_one(reader);
    on_clock(reader, heard, problems);
}

/// Fills on the main thread. A failure is a problem.
fn fill_checked(feeder: &mut Feeder<Ramp>, problems: &mut Vec<String>) {
    if let Err(e) = feeder.fill() {
        problems.push(format!("fill failed on the main thread: {e}"));
    }
}

/// Drops the halves in the order that frees the memory, then reports.
fn finish(reader: Reader, feeder: Feeder<Ramp>, problems: Vec<String>) {
    drop(reader);
    drop(feeder);
    assert!(problems.is_empty(), "{problems:#?}");
}

// ---------- Running ----------

/// Executions of the model under test. A plain `std` atomic: loom does not
/// see it, and it survives from one execution to the next.
static RUNS: AtomicUsize = AtomicUsize::new(0);

fn serial() -> MutexGuard<'static, ()> {
    MODELS.lock().unwrap_or_else(|e| e.into_inner())
}

fn builder(bound: usize) -> loom::model::Builder {
    let mut builder = loom::model::Builder::new();
    if builder.preemption_bound.is_none() {
        builder.preemption_bound = Some(bound);
    }
    builder.max_branches = builder.max_branches.max(20_000);
    builder
}

fn set_mutant(mutant: Option<Mutant>) {
    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = mutant;
}

/// Checks one variant. Returns how many executions loom explored.
fn run(model: fn(bool), yield_after: bool, bound: usize) -> usize {
    RUNS.store(0, StdOrdering::SeqCst);
    builder(bound).check(move || {
        RUNS.fetch_add(1, StdOrdering::Relaxed);
        model(yield_after);
    });
    RUNS.load(StdOrdering::SeqCst)
}

/// The model holds in both variants, and each explores more than a handful of
/// orderings. A failure panics with its message.
fn holds(model: fn(bool), bound: usize) {
    let _turn = serial();
    set_mutant(None);
    for yield_after in [false, true] {
        let runs = run(model, yield_after, bound);
        assert!(
            runs >= ORDERINGS,
            "only {runs} orderings explored (yield after the spawns: {yield_after})"
        );
    }
}

/// The mutant breaks the model in at least one variant.
fn catches(model: fn(bool), mutant: Mutant, bound: usize) {
    let _turn = serial();
    let mut caught = [false; 2];
    for (i, yield_after) in [false, true].into_iter().enumerate() {
        set_mutant(Some(mutant));
        let result = panic::catch_unwind(AssertUnwindSafe(|| run(model, yield_after, bound)));
        set_mutant(None);
        // A mutant caught as a data race stops mid-execution; nothing of it
        // may reach the next model.
        crate::graves::GRAVES.forget_all();
        caught[i] = result.is_err();
    }
    assert!(
        caught.contains(&true),
        "{mutant:?} was not caught, with or without a yield"
    );
}

// ---------- One lane: a reset only after release ----------

/// After the take: the feeder has not offered the lane again, and has not
/// thrown away the frames that the new owner is about to play.
fn check_left_alone(probe: &Shared, loaded: u64, when: &str, problems: &mut Vec<String>) {
    if probe.offer.peek() != NONE {
        problems.push(format!("{when}: the lane was offered again after the take"));
    }
    let written = probe.lanes[0].written();
    if written < loaded {
        problems.push(format!("{when}: written fell from {loaded} to {written}"));
    }
}

/// Before the spawns, one fill offers the lane and loads frames 0 and 1.
///
/// **The race.** The reader's take races two fills. The reader's side does
/// what the reader's first block does with the offer: it peeks, takes, and
/// peeks again. It does not report. So every fill's snapshot of the report
/// comes from before the take: "waiting", with 0 lanes taken. That is the
/// dangerous snapshot. In the full block it only happens when the block is
/// preempted between its take and its report. Here it happens in every
/// execution.
///
/// A fill that notices the take counts 1 lane taken. The counts differ, so it
/// must not reset the lane, whether it notices the take before, during or
/// after its snapshot. A fill that does not notice it sees the offer still
/// open, and must leave it alone.
///
/// **After the joins:**
///
/// 1. The take succeeded, and the reader's second peek saw no offer.
/// 2. No offer is open, and `written` has not fallen.
/// 3. One more fill, which now surely notices the take, still sees the old
///    report. Check 2 is repeated after it.
///
/// **The mutant.** `ResetWithoutRelease` needs no preemption, and is caught in
/// every execution. Whichever fill first notices the take sees "waiting" and
/// no offer. It resets the lane and offers it again. If neither racing fill
/// notices it, the fill after the joins does.
///
/// **Why the reader's report is left out.** The block that takes a lane
/// rewrites all 15 words of the report. A snapshot that races that write
/// branches on old or new for each word, in each of its tries. See the module
/// documentation.
fn release(yield_after: bool) {
    let Pair {
        reader,
        mut feeder,
        probe,
    } = pair(one_lane(Switch::Cut));
    let mut problems = Vec::new();
    fill_checked(&mut feeder, &mut problems);
    let token = probe.offer.peek();
    if token == NONE {
        problems.push("the first fill offered nothing".into());
    }
    let loaded = probe.lanes[0].written();

    let shared = Arc::clone(&probe);
    let r = thread::spawn(move || {
        let seen = shared.offer.peek();
        let took = token != NONE && seen == token && shared.offer.take(token);
        let after = shared.offer.peek();
        drop(shared);
        (took, after)
    });
    let f = thread::spawn(move || {
        let mut failed = Vec::new();
        for _ in 0..2 {
            if let Err(e) = feeder.fill() {
                failed.push(format!("fill failed: {e}"));
            }
        }
        (feeder, failed)
    });
    if yield_after {
        thread::yield_now();
    }
    let (took, after) = r.join().unwrap();
    let (mut feeder, failed) = f.join().unwrap();
    problems.extend(failed);

    if !took {
        problems.push("the offer was gone before the reader could take it".into());
    } else if after != NONE {
        problems.push("the reader saw the lane offered again right after its take".into());
    }
    check_left_alone(&probe, loaded, "after the race", &mut problems);
    fill_checked(&mut feeder, &mut problems);
    check_left_alone(&probe, loaded, "after one more fill", &mut problems);

    drop(probe);
    finish(reader, feeder, problems);
}

#[test]
fn one_lane_resets_only_after_release() {
    holds(release, RELEASE_BOUND);
}

#[test]
fn one_lane_catches_a_reset_without_release() {
    catches(release, Mutant::ResetWithoutRelease, RELEASE_BOUND);
}

// ---------- One lane: the crossfade tail ----------

/// **Before the spawns:**
///
/// 1. A fill offers the lane and loads frames 0 and 1.
/// 2. The reader plays frame 0 of A.
/// 3. A second fill notices the take and loads frames 2 and 3.
/// 4. The reader seeks to B with a crossfade. It now reports "waiting" with
///    the right count of lanes taken, and holds the lane for a tail of one
///    frame, as the fade is one frame long.
///
/// **The race.** The tail block (frame 1 of A, out of the only lane) races
/// one fill. That fill sees everything it needs to reset the lane except
/// `holding`. The tail must hear frame 1 of A, or silence.
///
/// **After the joins.** A fill and two blocks run, and each heard sample is
/// the frame at the clock in B.
///
/// **The mutant.** `ResetDuringTail` needs no preemption: the fill runs
/// whole before the tail. It resets the lane and writes frames 4 and 5 of B
/// into the slots the tail reads, so the tail hears 6.
fn tail(yield_after: bool) {
    let Pair {
        mut reader,
        mut feeder,
        probe,
    } = pair(one_lane(Switch::Crossfade));
    drop(probe);
    let mut problems = Vec::new();
    fill_checked(&mut feeder, &mut problems);
    let first = read_one(&mut reader);
    if first != value(0) {
        problems.push(format!("the first block heard {first}"));
    }
    fill_checked(&mut feeder, &mut problems);
    if reader.seek(B) != Ok(crate::Seek::Loading) {
        problems.push("a seek with one lane was not loading".into());
    }

    let r = thread::spawn(move || {
        let heard = read_one(&mut reader);
        (reader, heard)
    });
    let f = thread::spawn(move || {
        let failed = feeder.fill().err().map(|e| format!("fill failed: {e}"));
        (feeder, failed)
    });
    if yield_after {
        thread::yield_now();
    }
    let (mut reader, heard) = r.join().unwrap();
    let (mut feeder, failed) = f.join().unwrap();
    problems.extend(failed);

    if heard != 0.0 && heard != value(1) {
        problems.push(format!("the tail heard {heard}, not frame 1 of A"));
    }
    fill_checked(&mut feeder, &mut problems);
    read_checked(&mut reader, &mut problems);
    read_checked(&mut reader, &mut problems);

    finish(reader, feeder, problems);
}

#[test]
fn one_lane_keeps_the_lane_during_a_tail() {
    holds(tail, ONE_LANE_BOUND);
}

#[test]
fn one_lane_catches_a_reset_during_a_tail() {
    catches(tail, Mutant::ResetDuringTail, ONE_LANE_BOUND);
}

// ---------- A fault at a known frame ----------

/// The feeder loads three frames, publishes them, then marks a fault at frame
/// 3 and lowers it to frame 1. The reader looks twice. Whenever it sees a code:
///
/// * the frame is one of those marked, never "none";
/// * `written` is final;
/// * the frame never rises from one look to the next.
fn fault_frame(yield_after: bool) {
    let lane = Arc::new(Lane::new(1, 4));
    let code = Fault::Read.code();
    let feeder_lane = Arc::clone(&lane);

    let r = thread::spawn(move || {
        let mut problems = Vec::new();
        let mut last = NO_FRAME;
        for _ in 0..2 {
            let (seen, frame, _) = lane.fault_view();
            let written = lane.written();
            if seen != 0 {
                if frame != 3 && frame != 1 {
                    problems.push(format!("code {seen} with frame {frame}"));
                }
                if frame > last {
                    problems.push(format!("the frame rose from {last} to {frame}"));
                }
                if written != 3 {
                    problems.push(format!("a fault with written at {written}"));
                }
                last = frame;
            }
        }
        problems
    });
    let f = thread::spawn(move || {
        feeder_lane.write(0, 0, &[value(0), value(1), value(2)]);
        feeder_lane.publish(3);
        feeder_lane.mark_fault(3, code);
        feeder_lane.mark_fault(1, code);
    });
    if yield_after {
        thread::yield_now();
    }
    let problems = r.join().unwrap();
    f.join().unwrap();
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn a_fault_frame_comes_with_its_code() {
    holds(fault_frame, FAULT_BOUND);
}

#[test]
fn a_fault_frame_catches_a_late_frame() {
    catches(fault_frame, Mutant::FaultFrameLate, FAULT_BOUND);
}

// ---------- A fault at a known time ----------

/// As [`fault_frame`], for a fault at a plan time: the feeder marks time 3,
/// then lowers it to 1. Whenever the reader sees a code, the time is one of
/// those marked and never rises, and `written` is final.
fn fault_time(yield_after: bool) {
    let lane = Arc::new(Lane::new(1, 4));
    let code = Fault::Read.code();
    let feeder_lane = Arc::clone(&lane);

    let r = thread::spawn(move || {
        let mut problems = Vec::new();
        let mut last = NO_FRAME;
        for _ in 0..2 {
            let (seen, frame, time) = lane.fault_view();
            let written = lane.written();
            if seen != 0 {
                if frame != NO_FRAME {
                    problems.push(format!("a frame {frame} for a fault at a time"));
                }
                if time != 3 && time != 1 {
                    problems.push(format!("code {seen} with time {time}"));
                }
                if time > last {
                    problems.push(format!("the time rose from {last} to {time}"));
                }
                if written != 3 {
                    problems.push(format!("a fault with written at {written}"));
                }
                last = time;
            }
        }
        problems
    });
    let f = thread::spawn(move || {
        feeder_lane.write(0, 0, &[value(0), value(1), value(2)]);
        feeder_lane.publish(3);
        feeder_lane.mark_fault_time(3, code);
        feeder_lane.mark_fault_time(1, code);
    });
    if yield_after {
        thread::yield_now();
    }
    let problems = r.join().unwrap();
    f.join().unwrap();
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn a_fault_time_comes_with_its_code() {
    holds(fault_time, FAULT_BOUND);
}

#[test]
fn a_fault_time_catches_a_late_time() {
    catches(fault_time, Mutant::FaultTimeLate, FAULT_BOUND);
}

/// Frames 0 to 3 are loaded, and the reader plays frame 0. Then
/// `Feeder::fault_at(2)` races with three blocks.
///
/// While they race:
///
/// * every heard sample is the frame at the clock;
/// * once a block has counted the fault, no later block hears frame 2 or
///   later.
///
/// After both threads join, the next block (answer 3):
///
/// * is silent;
/// * leaves the state at `Failed`;
/// * leaves exactly one fault counted.
fn next_block(yield_after: bool) {
    let Pair {
        mut reader,
        mut feeder,
        probe,
    } = pair(one_lane(Switch::Cut));
    drop(probe);
    let mut setup = Vec::new();
    fill_checked(&mut feeder, &mut setup);
    fill_checked(&mut feeder, &mut setup);
    let first = read_one(&mut reader);
    if first != value(0) {
        setup.push(format!("the first block heard {first}"));
    }

    let r = thread::spawn(move || {
        let mut problems = setup;
        let mut counted = false;
        for _ in 0..3 {
            let heard = read_one(&mut reader);
            on_clock(&reader, heard, &mut problems);
            if counted && heard >= value(2) {
                problems.push(format!("heard {heard} after the fault was counted"));
            }
            counted = reader.counters().faults > 0;
        }
        (reader, problems)
    });
    let f = thread::spawn(move || {
        let failed = feeder
            .fault_at(2, Fault::Read)
            .err()
            .map(|_| "fault_at refused frame 2".to_string());
        (feeder, failed)
    });
    if yield_after {
        thread::yield_now();
    }
    let (mut reader, mut problems) = r.join().unwrap();
    let (feeder, failed) = f.join().unwrap();
    problems.extend(failed);

    let heard = read_one(&mut reader);
    if heard != 0.0 {
        problems.push(format!("the block after fault_at heard {heard}"));
    }
    let state = reader.state();
    if state != crate::State::Failed(Fault::Read) {
        problems.push(format!("the state after the fault is {state:?}"));
    }
    let faults = reader.counters().faults;
    if faults != 1 {
        problems.push(format!("{faults} faults counted"));
    }
    finish(reader, feeder, problems);
}

#[test]
fn a_fault_applies_from_the_next_block() {
    holds(next_block, FAULT_BOUND);
}

// ---------- One lane: requests from the feeder ----------

/// A request is adopted once and whole.
///
/// * **Once.** The request counts as one command: `cmd` never goes above 1.
/// * **Whole.** Once adopted, the place reported is exactly B. A torn request
///   would mix B with the empty request.
fn check_request(reader: &Reader, problems: &mut Vec<String>) {
    let cmd = reader.words.cmd;
    if cmd > 1 {
        problems.push(format!("one request became {cmd} commands"));
    }
    if cmd == 1 && reader.words.plan != B {
        problems.push(format!("adopted {:?}, not {B:?}", reader.words.plan));
    }
}

/// Before the spawns, a fill offers A and the reader plays frame 0.
///
/// **The race.** One block races the feeder's `seek(B)`, which writes the
/// request. The block's `try_load` can meet the request half written.
///
/// **After the joins**, four steps run on the main thread:
///
/// 1. a block, which adopts the request if the race did not;
/// 2. a fill, which resets the released lane for B;
/// 3. two more blocks.
///
/// After every block, the request was adopted once and whole, and the heard
/// sample is the frame at the clock.
///
/// **The mutants:**
///
/// * `RequestTwice` is caught in every execution. The reader adopts again at
///   the first block after the one that adopted, and `cmd` reaches 2.
/// * `NoFences` needs no preemption. The seek runs whole, then the block's
///   `try_load` reads the old even sequence, the new serial and the old frame,
///   and accepts the mixture. With the fences, the new serial forces the
///   second sequence load to see the write in progress, so the read is torn
///   and refused.
fn request(yield_after: bool) {
    let Pair {
        mut reader,
        mut feeder,
        probe,
    } = pair(one_lane(Switch::Cut));
    drop(probe);
    let mut problems = Vec::new();
    fill_checked(&mut feeder, &mut problems);
    let first = read_one(&mut reader);
    if first != value(0) {
        problems.push(format!("the first block heard {first}"));
    }

    let r = thread::spawn(move || {
        let heard = read_one(&mut reader);
        (reader, heard)
    });
    let f = thread::spawn(move || {
        let failed = feeder
            .seek(B)
            .err()
            .map(|_| "the feeder refused the seek".to_string());
        (feeder, failed)
    });
    if yield_after {
        thread::yield_now();
    }
    let (mut reader, heard) = r.join().unwrap();
    let (mut feeder, failed) = f.join().unwrap();
    problems.extend(failed);

    on_clock(&reader, heard, &mut problems);
    check_request(&reader, &mut problems);

    read_checked(&mut reader, &mut problems);
    check_request(&reader, &mut problems);
    fill_checked(&mut feeder, &mut problems);
    for _ in 0..2 {
        read_checked(&mut reader, &mut problems);
        check_request(&reader, &mut problems);
    }

    finish(reader, feeder, problems);
}

#[test]
fn one_lane_adopts_a_request_once() {
    holds(request, ONE_LANE_BOUND);
}

#[test]
fn one_lane_catches_a_request_adopted_twice() {
    catches(request, Mutant::RequestTwice, ONE_LANE_BOUND);
}

#[test]
fn one_lane_catches_a_torn_request() {
    catches(request, Mutant::NoFences, ONE_LANE_BOUND);
}

// ---------- P1: the feeder's room ends at the reported clock plus a lane ----------

/// A file longer than a lane, so the feeder is held back by the room alone.
struct LongRamp;

impl Frames for LongRamp {
    fn info(&self) -> Info {
        Info {
            frames: 4 * CAP as u64,
            ..info()
        }
    }

    fn preferred(&self) -> usize {
        2
    }

    fn read(&mut self, frame: u64, outs: &mut [&mut [f32]]) -> Result<(), StreamError> {
        Ramp.read(frame, outs)
    }
}

/// **Before the spawns:** four fills load a whole lane (frames 0 to 7) and the
/// reader plays frame 0, so the reported clock is 1 and the room is 1 frame,
/// less than a step.
///
/// **The race:** the reader plays frames 1 and 2 while the feeder fills once.
/// The feeder may write frames 8 and 9 (indices 0 and 1) only after the
/// reader has reported a clock past frame 1. With one frame too much room
/// (`RoomPastClock`) it writes index 1 while the reader may be copying frame
/// 1 from it, which loom reports as a data race.
fn room(yield_after: bool) {
    let shared = Arc::new(Shared::one(1, CAP));
    let words = Words {
        plan: Place::default(),
        ..Words::default()
    };
    shared.report.store(&words.pack());
    let long = LongRamp.info();
    let play = one_lane(Switch::Cut);
    let mut reader = Reader::new(Arc::clone(&shared), long, FULL, FadeCurve::Linear, words);
    reader.set_play(play);
    let mut feeder = Feeder::new(shared, LongRamp, long, FULL, words);
    feeder.set_play(play);
    let mut problems = Vec::new();
    for _ in 0..4 {
        if let Err(e) = feeder.fill() {
            problems.push(format!("fill failed on the main thread: {e}"));
        }
    }
    read_checked(&mut reader, &mut problems);

    let r = thread::spawn(move || {
        let mut problems = problems;
        for _ in 0..2 {
            read_checked(&mut reader, &mut problems);
        }
        (reader, problems)
    });
    let f = thread::spawn(move || {
        let failed = feeder.fill().err().map(|e| format!("fill failed: {e}"));
        (feeder, failed)
    });
    if yield_after {
        thread::yield_now();
    }
    let (reader, mut problems) = r.join().unwrap();
    let (feeder, failed) = f.join().unwrap();
    problems.extend(failed);
    drop(reader);
    drop(feeder);
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn the_feeder_writes_only_where_the_reader_has_passed() {
    holds(room, FAULT_BOUND);
}

#[test]
fn the_feeder_writing_one_frame_too_far_is_a_data_race() {
    catches(room, Mutant::RoomPastClock, FAULT_BOUND);
}
