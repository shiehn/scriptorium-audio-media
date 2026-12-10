//! The options of `Play`: per-block decisions, cuts, one lane, faults at known
//! frames, and the new counters.
//!
//! The source gives file frame `f` the value `f + 1`, so silence never looks
//! like a frame. Its `preferred` is 1, so `Feeder::hold` stops loading exactly.
//! A lane is 0.1 s at 1 kHz, about 100 frames. The fade is 4 frames.
//!
//! Expected gains use the expressions of section 1, in `f32` and in this order:
//!
//! * fade-in: `(g0 + (f − from + 1) as f32 / F as f32).min(1.0)`;
//! * fade-out: `g0 * (end − f) as f32 / len as f32`.
//!
//! A frame at gain 1 is copied, and a frame at gain 0 is `+0.0`. Outputs are
//! compared bit for bit.

use scriptorium_stream::{
    Again, Config, Counters, Decide, Fade, FadeCurve, Fault, Feeder, Frames, Info, Lanes, Loop,
    LoopError, OutOfRange, Place, Play, Reader, SampleCell, Seek, State, StreamError, Switch,
    stream, stream_in,
};
use std::ops::Range;

const RATE: f64 = 1_000.0;
const FRAMES: u64 = 1_000;
const F: u32 = 4;
const SECONDS: f64 = 0.1;

// ---------- The source ----------

/// The sample of file frame `frame`. Never 0, and exact in `f32`.
fn value(frame: u64) -> f32 {
    (frame + 1) as f32
}

/// Every frame carries its own number. From `bad` on, reads fail with
/// `StreamError::FaultAt`, after filling the good frames before it.
struct Ramp {
    preferred: usize,
    bad: Option<(u64, Fault)>,
}

impl Ramp {
    fn new(preferred: usize) -> Self {
        Self {
            preferred,
            bad: None,
        }
    }

    fn failing(preferred: usize, frame: u64, fault: Fault) -> Self {
        Self {
            preferred,
            bad: Some((frame, fault)),
        }
    }
}

impl Frames for Ramp {
    fn info(&self) -> Info {
        Info {
            channels: 1,
            sample_rate: RATE,
            frames: FRAMES,
        }
    }

    fn preferred(&self) -> usize {
        self.preferred
    }

    fn read(&mut self, frame: u64, outs: &mut [&mut [f32]]) -> Result<(), StreamError> {
        let n = outs.iter().map(|o| o.len()).min().unwrap_or(0);
        let good = match self.bad {
            Some((k, _)) => k.saturating_sub(frame).min(n as u64) as usize,
            None => n,
        };
        for out in outs.iter_mut() {
            for (i, sample) in out[..good].iter_mut().enumerate() {
                *sample = value(frame + i as u64);
            }
        }
        match self.bad {
            Some((k, fault)) if good < n => Err(StreamError::FaultAt { frame: k, fault }),
            _ => Ok(()),
        }
    }
}

// ---------- Streams ----------

/// The application's options.
fn app() -> Play {
    Play::default()
        .decide(Decide::PerBlock)
        .switch(Switch::Cut)
        .lanes(Lanes::One)
}

fn config(play: Play) -> Config {
    Config {
        seconds: SECONDS,
        fade: Fade {
            frames: Some(F),
            curve: FadeCurve::Linear,
        },
        play,
        ..Config::default()
    }
}

fn open(play: Play) -> (Reader, Feeder<Ramp>) {
    stream(Ramp::new(1), config(play)).unwrap()
}

/// Calls `fill` until there is nothing to do now. Returns the errors.
fn fill_all(feeder: &mut Feeder<Ramp>) -> Vec<StreamError> {
    let mut errors = Vec::new();
    for _ in 0..100_000 {
        match feeder.fill() {
            Ok(need) if need.again == Again::Now => {}
            Ok(_) => return errors,
            Err(e) => errors.push(e),
        }
    }
    panic!("fill never settled");
}

#[track_caller]
fn fill_clean(feeder: &mut Feeder<Ramp>) {
    let errors = fill_all(feeder);
    assert!(errors.is_empty(), "{errors:?}");
}

/// Reads one block of `n` frames.
fn block(reader: &mut Reader, n: usize) -> Vec<f32> {
    let mut out = vec![f32::NAN; n];
    reader.read(&mut [&mut out[..]]);
    out
}

// ---------- Expected output ----------

/// Frames `from` to `from + n`, exact.
fn exact(from: u64, n: u64) -> Vec<f32> {
    (from..from + n).map(value).collect()
}

/// The frames at plan times `times` of a plan starting at file frame `base`,
/// at the gains `gain` gives.
fn shaped(base: u64, times: Range<u64>, gain: impl Fn(u64) -> f32) -> Vec<f32> {
    times
        .map(|t| {
            let (g, sample) = (gain(t), value(base + t));
            if g >= 1.0 {
                sample
            } else if g > 0.0 {
                sample * g
            } else {
                0.0
            }
        })
        .collect()
}

/// A fade-in from 0 whose first frame is `from`.
fn fade_in(from: u64) -> impl Fn(u64) -> f32 {
    move |t| (0.0f32 + (t - from + 1) as f32 / F as f32).min(1.0)
}

/// A fade-out from `g0`, ending at `end` over `len` frames.
fn fade_out(g0: f32, end: u64, len: u64) -> impl Fn(u64) -> f32 {
    move |t| {
        if t >= end {
            0.0
        } else if t < end - len {
            g0
        } else {
            g0 * (end - t) as f32 / len as f32
        }
    }
}

#[track_caller]
fn assert_heard(got: &[f32], want: &[f32]) {
    let bits = |s: &[f32]| s.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
    assert_eq!(bits(got), bits(want), "heard {got:?}, wanted {want:?}");
}

// ---------- Defaults and setup ----------

#[test]
fn defaults_are_the_behaviour_of_earlier_versions() {
    let play = Play::default();
    assert_eq!(play.decide, Decide::PerFrame);
    assert_eq!(play.switch, Switch::Crossfade);
    assert_eq!(play.lanes, Lanes::Two);
    assert_eq!(Config::default().play, play);

    let (mut reader, mut feeder) = stream(Ramp::new(64), Config::default()).unwrap();
    assert_eq!(reader.play(), play);
    assert_eq!(feeder.play(), play);
    fill_clean(&mut feeder);
    let mut heard = Vec::new();
    for _ in 0..125 {
        heard.extend(block(&mut reader, 8));
    }
    assert_heard(&heard, &exact(0, FRAMES));
    assert_eq!(reader.state(), State::Ended);
    assert_eq!(reader.counters(), Counters::default());
}

#[test]
fn stream_in_asks_for_one_lane_of_memory_with_one_lane() {
    let cap = (SECONDS * RATE).ceil() as usize;
    for (play, want) in [(app(), vec![cap]), (Play::default(), vec![cap, cap])] {
        let mut calls = Vec::new();
        let made = stream_in(Ramp::new(1), config(play), |slots| {
            calls.push(slots);
            (0..slots)
                .map(|_| SampleCell::default())
                .collect::<Box<[SampleCell]>>()
        });
        assert!(made.is_ok());
        assert_eq!(calls, want, "{play:?}");
    }
}

#[test]
fn per_block_decisions_need_a_fade_of_at_most_a_quarter_lane() {
    let with = |play: Play, frames: u32| {
        let mut config = config(play);
        config.fade.frames = Some(frames);
        stream(Ramp::new(1), config)
    };
    let per_block = Play::default().decide(Decide::PerBlock);
    assert!(matches!(with(per_block, 26), Err(StreamError::Invalid(_))));
    assert!(with(per_block, 25).is_ok());
    assert!(with(Play::default(), 26).is_ok());
}

// ---------- Normal play, the end ----------

#[test]
fn a_normal_first_block_plays_at_full_gain_and_the_end_is_exact() {
    let config = Config {
        start: Place {
            frame: 990,
            looped: None,
        },
        ..config(app())
    };
    let (mut reader, mut feeder) = stream(Ramp::new(1), config).unwrap();
    fill_clean(&mut feeder);
    assert!(
        reader.is_ready_for(1_000),
        "everything up to the end is loaded"
    );
    let mut out = vec![f32::NAN; 16];
    let done = reader.read(&mut [&mut out[..]]);
    let mut want = exact(990, 10);
    want.extend([0.0; 6]);
    assert_heard(&out, &want);
    assert_eq!(done.played, 10);
    assert_eq!(done.state, State::Ended);
    assert_eq!(reader.position(), FRAMES);
    assert_eq!(reader.clock(), 10);
    assert_eq!(reader.counters(), Counters::default());
}

// ---------- Lateness ----------

#[test]
fn a_late_block_fades_out_to_the_loaded_end_and_fades_back_in() {
    let (mut reader, mut feeder) = open(app());
    feeder.hold(Some(20));
    fill_clean(&mut feeder);

    assert_heard(&block(&mut reader, 8), &exact(0, 8));
    // 12 loaded, 8 + 4 needed: still normal.
    assert_heard(&block(&mut reader, 8), &exact(8, 8));
    // 4 loaded: fade out over 4 frames, ending at 20.
    assert_heard(
        &block(&mut reader, 8),
        &shaped(0, 16..24, fade_out(1.0, 20, 4)),
    );
    assert_eq!(reader.state(), State::Late);
    // Nothing loaded: silent, and the clock runs on.
    assert_heard(&block(&mut reader, 8), &[0.0; 8]);
    assert_eq!(reader.clock(), 32);
    assert_eq!(reader.position(), 32);
    assert_eq!(
        reader.counters(),
        Counters {
            late_events: 1,
            late_frames: 12,
            loading_frames: 0,
            faded_frames: 3,
            late_blocks: 2,
            silenced_frames: 12,
            faults: 0,
        }
    );

    feeder.hold(None);
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &shaped(0, 32..40, fade_in(32)));
    assert_heard(&block(&mut reader, 8), &exact(40, 8));
    assert_eq!(reader.state(), State::Playing);
    let counters = reader.counters();
    assert_eq!(counters.faded_frames, 6);
    assert_eq!(counters.late_blocks, 2);
    assert_eq!(counters.silenced_frames, 12);
}

#[test]
fn a_start_that_is_not_normal_keeps_time_in_silence_then_fades_in() {
    let (mut reader, mut feeder) = open(app());
    // Answer 11: a block waiting for the start is late and silenced.
    assert_heard(&block(&mut reader, 8), &[0.0; 8]);
    assert_eq!(reader.clock(), 8);
    assert_eq!(reader.state(), State::Loading);
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &shaped(0, 8..16, fade_in(8)));
    assert_eq!(
        reader.counters(),
        Counters {
            late_events: 0,
            late_frames: 0,
            loading_frames: 8,
            faded_frames: 3,
            late_blocks: 1,
            silenced_frames: 8,
            faults: 0,
        }
    );
}

#[test]
fn a_fade_out_from_a_fade_in_starts_at_the_last_gain_heard() {
    let (mut reader, mut feeder) = open(app());
    feeder.hold(Some(5));
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &[0.0; 8]);

    feeder.hold(Some(13));
    fill_clean(&mut feeder);
    // 5 loaded, 1 + 4 needed: the fade-in begins.
    assert_heard(&block(&mut reader, 1), &shaped(0, 8..9, fade_in(8)));
    // 4 loaded: late. g0 is the gain of frame 8, 0.25, not that of frame 9.
    let heard = block(&mut reader, 1);
    assert_heard(&heard, &shaped(0, 9..10, fade_out(0.25, 13, 4)));
    assert_ne!(heard[0].to_bits(), (value(9) * 0.5).to_bits());
    assert_heard(
        &block(&mut reader, 1),
        &shaped(0, 10..11, fade_out(0.25, 13, 4)),
    );
    assert_eq!(reader.counters().late_events, 1);
}

#[test]
fn a_fade_out_whose_end_moves_earlier_keeps_g0() {
    let (mut reader, mut feeder) = open(app());
    feeder.hold(Some(20));
    fill_clean(&mut feeder);
    block(&mut reader, 8);
    block(&mut reader, 8);
    assert_heard(
        &block(&mut reader, 2),
        &shaped(0, 16..18, fade_out(1.0, 20, 4)),
    );
    // Frame 19 turns out bad: the end moves to 19, and len to 1.
    feeder.fault_at(19, Fault::Read).unwrap();
    // The documented step back up to g0, then 0 at the new end.
    assert_heard(
        &block(&mut reader, 2),
        &shaped(0, 18..20, fade_out(1.0, 19, 1)),
    );
    assert_eq!(reader.counters().faults, 1);
}

#[test]
fn short_fade_outs_hold_one_frame_or_cut() {
    // Answer 8: one frame left plays at g0, then 0.
    let (mut reader, mut feeder) = open(app());
    fill_clean(&mut feeder);
    block(&mut reader, 8);
    feeder.fault_at(9, Fault::Read).unwrap();
    assert_heard(&block(&mut reader, 4), &[value(8), 0.0, 0.0, 0.0]);
    assert_eq!(reader.counters().late_events, 0, "a fault is not lateness");

    // No frame left: an instant cut.
    let (mut reader, mut feeder) = open(app());
    fill_clean(&mut feeder);
    block(&mut reader, 8);
    feeder.fault_at(8, Fault::Read).unwrap();
    assert_heard(&block(&mut reader, 4), &[0.0; 4]);
}

#[test]
fn a_read_of_no_frames_is_not_a_block() {
    let (mut reader, mut feeder) = open(app());
    let mut empty: [f32; 0] = [];
    let done = reader.read(&mut [&mut empty[..]]);
    assert_eq!(done.played, 0);
    let mut none: [&mut [f32]; 0] = [];
    reader.read(&mut none);
    assert_eq!(reader.clock(), 0);
    assert_eq!(reader.counters(), Counters::default());
    // So the first real block is still the fresh start, at full gain.
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &exact(0, 8));
}

#[test]
fn hold_and_is_ready_for_script_lateness_exactly() {
    let (mut reader, mut feeder) = open(app());
    feeder.hold(Some(20));
    fill_clean(&mut feeder);
    assert!(reader.is_ready_for(16));
    assert!(!reader.is_ready_for(17));
    assert_eq!(reader.is_ready(), reader.is_ready_for(1));
    assert_eq!(reader.clock(), 0, "asking changes nothing");
    assert_heard(&block(&mut reader, 16), &exact(0, 16));
    assert_eq!(reader.clock(), 16);

    // For a seek, plan time counts from 0 at its first frame.
    assert_eq!(
        reader.seek(Place {
            frame: 500,
            looped: None
        }),
        Ok(Seek::Loading)
    );
    assert_eq!(reader.clock(), 0);
    feeder.hold(Some(10));
    fill_clean(&mut feeder);
    assert!(reader.is_ready_for(6));
    assert!(!reader.is_ready_for(7));
    assert_heard(&block(&mut reader, 6), &exact(500, 6));
    assert_eq!(reader.counters(), Counters::default());
}

// ---------- Switches ----------

#[test]
fn a_reader_seek_cuts_at_once() {
    let to = Place {
        frame: 500,
        looped: None,
    };

    // Not loaded at the first block: silent, then a fade-in.
    let (mut reader, mut feeder) = open(app());
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &exact(0, 8));
    assert_eq!(reader.seek(to), Ok(Seek::Loading));
    assert_eq!(reader.position(), 500);
    assert_heard(&block(&mut reader, 8), &[0.0; 8]);
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &shaped(500, 8..16, fade_in(8)));
    assert_eq!(reader.position(), 516);
    assert_eq!(reader.state(), State::Playing);
    assert_eq!(
        reader.counters(),
        Counters {
            late_events: 0,
            late_frames: 0,
            loading_frames: 8,
            faded_frames: 3,
            late_blocks: 1,
            silenced_frames: 8,
            faults: 0,
        }
    );

    // Loaded at the first block: full gain, no fade.
    let (mut reader, mut feeder) = open(app());
    fill_clean(&mut feeder);
    block(&mut reader, 8);
    reader.seek(to).unwrap();
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &exact(500, 8));
    assert_eq!(reader.counters(), Counters::default());
}

#[test]
fn a_feeder_seek_with_one_lane_cuts_at_the_next_block() {
    let (mut reader, mut feeder) = open(app());
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &exact(0, 8));
    feeder
        .seek(Place {
            frame: 300,
            looped: None,
        })
        .unwrap();
    assert!(!reader.is_ready_for(1), "a request is waiting");
    assert_heard(&block(&mut reader, 8), &[0.0; 8]);
    assert_eq!(reader.position(), 308);
    assert_eq!(reader.clock(), 8);
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &shaped(300, 8..16, fade_in(8)));
    let counters = reader.counters();
    assert_eq!(counters.late_blocks, 1);
    assert_eq!(counters.loading_frames, 8);
    assert_eq!(counters.silenced_frames, 8);
}

#[test]
fn one_lane_with_a_crossfade_fades_the_old_place_out_of_the_ring() {
    let play = app().switch(Switch::Crossfade);
    let (mut reader, mut feeder) = open(play);
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &exact(0, 8));
    let to = Place {
        frame: 300,
        looped: None,
    };
    assert_eq!(reader.seek(to), Ok(Seek::Loading));
    // The feeder must leave the ring alone while the old place fades out.
    fill_clean(&mut feeder);
    assert_heard(
        &block(&mut reader, 8),
        &shaped(0, 8..16, fade_out(1.0, 12, 4)),
    );
    assert_eq!(reader.position(), 308);
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &exact(308, 8));
    assert_eq!(
        reader.counters(),
        Counters {
            late_events: 0,
            late_frames: 0,
            loading_frames: 8,
            faded_frames: 3,
            late_blocks: 1,
            silenced_frames: 8,
            faults: 0,
        }
    );
}

#[test]
fn one_lane_refuses_loop_changes_while_playing() {
    let (mut reader, mut feeder) = open(app());
    assert_eq!(
        reader.try_set_loop(Loop::new(990, 1_001)),
        Err(LoopError::OutOfRange)
    );
    // Waiting: allowed.
    assert_eq!(reader.try_set_loop(Loop::new(0, 50)), Ok(()));
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &exact(0, 8));

    assert_eq!(reader.try_set_loop(None), Err(LoopError::Playing));
    assert_eq!(reader.set_loop(None), Err(OutOfRange));
    assert_eq!(feeder.try_set_loop(None), Err(LoopError::Playing));
    assert_eq!(feeder.set_loop(None), Err(OutOfRange));

    // The feeder may still change the loop of its own waiting seek.
    feeder
        .seek(Place {
            frame: 300,
            looped: None,
        })
        .unwrap();
    assert_eq!(feeder.try_set_loop(Loop::new(300, 310)), Ok(()));
    assert_heard(&block(&mut reader, 8), &[0.0; 8]);
    assert_eq!(reader.position(), 308);
    assert_eq!(reader.clock(), 8);
}

#[test]
fn one_lane_prepares_nothing() {
    let (mut reader, mut feeder) = open(app());
    let at = Place {
        frame: 500,
        looped: None,
    };
    assert_eq!(reader.prepare(at), Ok(()));
    assert_eq!(
        feeder.prepare(Place {
            frame: 600,
            looped: None
        }),
        Ok(())
    );
    fill_clean(&mut feeder);
    assert!(!reader.is_prepared(at));
    block(&mut reader, 8);
    fill_clean(&mut feeder);
    assert!(!reader.is_prepared(at));
    assert_eq!(reader.seek(at), Ok(Seek::Loading));
}

// ---------- Faults ----------

#[test]
fn fault_at_lowers_an_earlier_fault_and_the_counters_follow() {
    let (mut reader, mut feeder) = open(app());
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &exact(0, 8));

    feeder.fault_at(60, Fault::Read).unwrap();
    feeder.fault_at(40, Fault::Read).unwrap(); // lowers 60
    feeder.fault_at(50, Fault::Read).unwrap(); // changes nothing
    assert_eq!(feeder.fault_at(FRAMES + 1, Fault::Read), Err(OutOfRange));
    assert_eq!(feeder.fault_at(FRAMES, Fault::Read), Ok(()));

    for from in [8, 16, 24] {
        assert_heard(&block(&mut reader, 8), &exact(from, 8));
    }
    assert_eq!(reader.counters().faults, 0);
    // The fade-out ends exactly at the fault, frame 40.
    assert_heard(
        &block(&mut reader, 8),
        &shaped(0, 32..40, fade_out(1.0, 40, 4)),
    );
    assert_eq!(reader.counters().faults, 1);
    // Answer 2: the clock runs on past the fault, silent, in `Failed`.
    assert_heard(&block(&mut reader, 8), &[0.0; 8]);
    assert_eq!(reader.state(), State::Failed(Fault::Read));
    assert_heard(&block(&mut reader, 8), &[0.0; 8]);
    assert_eq!(reader.clock(), 56);
    assert_eq!(
        reader.counters(),
        Counters {
            late_events: 0,
            late_frames: 0,
            loading_frames: 0,
            faded_frames: 3,
            late_blocks: 0,
            silenced_frames: 16,
            faults: 1,
        }
    );

    // Answer 10: counted once per reader, not again after a switch.
    assert_eq!(reader.seek(Place::default()), Ok(Seek::Loading));
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &exact(0, 8));
    for _ in 0..5 {
        block(&mut reader, 8);
    }
    assert_eq!(reader.state(), State::Failed(Fault::Read));
    assert_eq!(reader.counters().faults, 1);
}

#[test]
fn a_fault_from_the_source_ends_the_sound_at_its_frame() {
    // Reads of 7 frames: the one from frame 28 holds two good frames.
    let source = Ramp::failing(7, 30, Fault::Decode);
    let (mut reader, mut feeder) = stream(source, config(app())).unwrap();
    let errors = fill_all(&mut feeder);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(matches!(
        errors[0],
        StreamError::FaultAt {
            frame: 30,
            fault: Fault::Decode
        }
    ));
    for from in [0, 8, 16] {
        assert_heard(&block(&mut reader, 8), &exact(from, 8));
    }
    assert_heard(
        &block(&mut reader, 8),
        &shaped(0, 24..32, fade_out(1.0, 30, 4)),
    );
    assert_heard(&block(&mut reader, 8), &[0.0; 8]);
    assert_eq!(reader.state(), State::Failed(Fault::Decode));
    let counters = reader.counters();
    assert_eq!(counters.faults, 1);
    assert_eq!(counters.late_blocks, 0);
    assert_eq!(counters.late_frames, 0);
    assert_eq!(counters.silenced_frames, 10);
}

#[test]
fn retry_forgets_a_fault_at_a_known_frame() {
    let (mut reader, mut feeder) = open(app());
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &exact(0, 8));
    feeder.fault_at(20, Fault::Read).unwrap();
    assert_heard(&block(&mut reader, 8), &exact(8, 8));
    assert_heard(
        &block(&mut reader, 8),
        &shaped(0, 16..24, fade_out(1.0, 20, 4)),
    );
    assert_heard(&block(&mut reader, 8), &[0.0; 8]);
    assert_eq!(reader.state(), State::Failed(Fault::Read));

    feeder.retry();
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &shaped(0, 32..40, fade_in(32)));
    assert_eq!(reader.state(), State::Playing);
    assert_eq!(reader.counters().faults, 1);
}

// ---------- Per-frame decisions keep their counters consistent ----------

#[test]
fn per_frame_decisions_count_late_blocks() {
    let (mut reader, mut feeder) = open(Play::default());
    feeder.hold(Some(20));
    fill_clean(&mut feeder);
    for _ in 0..5 {
        block(&mut reader, 8);
    }
    let counters = reader.counters();
    assert!(counters.late_frames > 0, "{counters:?}");
    assert!(counters.late_blocks > 0, "{counters:?}");
    assert!(counters.silenced_frames > 0, "{counters:?}");
    assert_eq!(counters.faults, 0);
}

// ---------- Every combination ----------

/// Fills and reads until a block plays the plan that starts at `from`, exactly.
fn settle(reader: &mut Reader, feeder: &mut Feeder<Ramp>, from: u64, label: &str) {
    for _ in 0..60 {
        let errors = fill_all(feeder);
        assert!(errors.is_empty(), "{label}: {errors:?}");
        let (at, clock) = (reader.position(), reader.clock());
        let heard = block(reader, 8);
        let whole = (0..8).all(|i| heard[i as usize] == value(at + i));
        if at == from + clock && whole {
            return;
        }
    }
    panic!("{label}: never played frame {from} on at full gain");
}

#[test]
fn every_combination_plays_seeks_and_follows_the_feeder() {
    for decide in [Decide::PerFrame, Decide::PerBlock] {
        for switch in [Switch::Crossfade, Switch::Cut] {
            for lanes in [Lanes::Two, Lanes::One] {
                let play = Play::default().decide(decide).switch(switch).lanes(lanes);
                let label = format!("{play:?}");
                let (mut reader, mut feeder) = open(play);
                assert_eq!(reader.play(), play);
                assert_eq!(feeder.play(), play);
                fill_clean(&mut feeder);
                for _ in 0..3 {
                    block(&mut reader, 8);
                }
                reader
                    .seek(Place {
                        frame: 300,
                        looped: None,
                    })
                    .unwrap();
                settle(&mut reader, &mut feeder, 300, &label);
                feeder
                    .seek(Place {
                        frame: 600,
                        looped: None,
                    })
                    .unwrap();
                settle(&mut reader, &mut feeder, 600, &label);
                assert_eq!(reader.state(), State::Playing, "{label}");
            }
        }
    }
}

/// A fault at a time names one moment of one pass of a loop: the frames at the same place in
/// earlier passes, and before it in its own pass, still play, and loaded frames past it never
/// do. `fault_at` of the same file frame would have stopped the first pass instead.
#[test]
fn fault_at_clock_stops_one_pass_of_a_loop() {
    let looped = Loop::new(10, 40);
    let mut cfg = config(app());
    cfg.start = Place { frame: 10, looped };
    let (mut reader, mut feeder) = stream(Ramp::new(1), cfg).unwrap();
    fill_clean(&mut feeder);
    // Time 70 is file frame 10 + 70 % 30 = 20, in the third pass. Frames up to time 100 are loaded.
    feeder.fault_at_clock(80, Fault::Read);
    feeder.fault_at_clock(70, Fault::Read); // lowers 80
    feeder.fault_at_clock(75, Fault::Read); // changes nothing
    fill_clean(&mut feeder);
    let at = |t: u64| value(10 + t % 30);
    let mut heard = Vec::new();
    for _ in 0..8 {
        heard.extend(block(&mut reader, 8));
    }
    assert_eq!(reader.counters().faults, 0, "not reached by time 64");
    heard.extend(block(&mut reader, 8));
    assert_eq!(reader.counters().faults, 1);
    // Times 0 to 63 play in full, file frame 20 included at times 10 and 40. The block at 64
    // has only 6 frames before the fault, so it fades out over the last 4 of them.
    let fade = fade_out(1.0, 70, u64::from(F));
    let want: Vec<f32> = (0..72)
        .map(|t| {
            let g = fade(t);
            if g >= 1.0 {
                at(t)
            } else if g > 0.0 {
                at(t) * g
            } else {
                0.0
            }
        })
        .collect();
    assert_heard(&heard, &want);
    assert_heard(&block(&mut reader, 8), &[0.0; 8]);
    assert_eq!(reader.state(), State::Failed(Fault::Read));

    feeder.retry();
    fill_clean(&mut feeder);
    assert_eq!(reader.seek(Place { frame: 10, looped }), Ok(Seek::Loading));
    fill_clean(&mut feeder);
    assert_heard(&block(&mut reader, 8), &(0..8).map(at).collect::<Vec<_>>());
}

/// Nothing at or past a fault's time is loaded, and a later, higher time does not raise the
/// limit. After `retry`, with nothing loaded since, the reader goes late at the fault.
#[test]
fn fault_at_clock_loads_nothing_from_its_time_on() {
    let (mut reader, mut feeder) = open(app());
    feeder.fault_at_clock(30, Fault::Read);
    feeder.fault_at_clock(50, Fault::Read); // changes nothing
    fill_clean(&mut feeder);
    feeder.retry();
    let mut heard = Vec::new();
    for _ in 0..4 {
        heard.extend(block(&mut reader, 8));
    }
    // Times 0 to 23 play in full; the block at 24 has 6 loaded frames and fades out over the
    // last 4 as a late block, ending at 30; then silence.
    assert_heard(&heard, &shaped(0, 0..32, fade_out(1.0, 30, u64::from(F))));
    assert_eq!(reader.counters().faults, 0, "retry forgot the fault");
    assert!(reader.counters().late_blocks > 0);
}

#[test]
fn each_block_reports_the_state_a_fresh_look_would() {
    // The state a block returns equals `state()` right after it, through a
    // fade-out that ends at a fault and the silence after it. (The reader
    // skips its second look at the lane on steady blocks.)
    let (mut reader, mut feeder) =
        stream(Ramp::failing(16, 40, Fault::Read), config(app())).unwrap();
    for _ in 0..8 {
        let _ = feeder.fill();
    }
    let mut out = [0.0; 8];
    let mut states = Vec::new();
    for _ in 0..7 {
        let block = reader.read(&mut [&mut out[..]]);
        assert_eq!(block.state, reader.state(), "after {states:?}");
        states.push(block.state);
    }
    assert_eq!(&states[..4], &[State::Playing; 4]);
    assert_eq!(states[6], State::Failed(Fault::Read), "{states:?}");
}
