//! The twin: this crate against 0.1 (`scriptorium-stream` at git rev `d5ab085`,
//! the last release with atomic sample storage), driven by the same random
//! commands, one thread. Every output sample must match by its bits, and every
//! block's result, state and counters must match too.
//!
//! The plain ring changed how samples are stored, not what is heard, so any
//! difference is a bug in the new storage or in the steady-state shortcut.

use scriptorium_stream as new;
use scriptorium_stream_v01 as old;

/// The sample of file frame `frame` on `channel`: arbitrary bits, but finite,
/// so fades multiply real numbers.
fn sample(seed: u64, frame: u64, channel: usize) -> f32 {
    let mut x = seed ^ frame.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ ((channel as u64) << 61);
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    (x as i32) as f32 / 2_147_483_648.0
}

#[derive(Clone, Copy, Debug)]
struct Src {
    seed: u64,
    channels: usize,
    frames: u64,
    preferred: usize,
    /// Reads from this frame on fail, after the good frames before it.
    bad: Option<u64>,
}

impl Src {
    fn fill(&self, frame: u64, outs: &mut [&mut [f32]]) -> Option<u64> {
        let n = outs.iter().map(|o| o.len()).min().unwrap_or(0);
        let good = match self.bad {
            Some(k) => k.saturating_sub(frame).min(n as u64) as usize,
            None => n,
        };
        for (c, out) in outs.iter_mut().enumerate() {
            for (i, s) in out[..good].iter_mut().enumerate() {
                *s = sample(self.seed, frame + i as u64, c);
            }
        }
        self.bad.filter(|_| good < n)
    }
}

macro_rules! frames_for {
    ($m:ident) => {
        impl $m::Frames for Twin<$m::Info> {
            fn info(&self) -> $m::Info {
                $m::Info {
                    channels: self.src.channels,
                    sample_rate: 1_000.0,
                    frames: self.src.frames,
                }
            }
            fn preferred(&self) -> usize {
                self.src.preferred
            }
            fn read(&mut self, frame: u64, outs: &mut [&mut [f32]]) -> Result<(), $m::StreamError> {
                match self.src.fill(frame, outs) {
                    Some(k) => Err($m::StreamError::FaultAt {
                        frame: k,
                        fault: $m::Fault::Read,
                    }),
                    None => Ok(()),
                }
            }
        }
    };
}

/// One crate's view of the source (the type parameter only picks the impl).
struct Twin<I> {
    src: Src,
    _of: std::marker::PhantomData<I>,
}

frames_for!(new);
frames_for!(old);

#[derive(Clone, Copy, Debug)]
enum Op {
    Fill(u32),
    Read(usize),
    Seek(u64, Option<(u64, u64)>),
    FeederSeek(u64),
    SetLoop(Option<(u64, u64)>),
    Prepare(u64),
    FaultAt(u64),
    FaultAtClock(u64),
    Retry,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    src: Src,
    seconds: f64,
    fade: u32,
    smooth: bool,
    per_block: bool,
    cut: bool,
    one_lane: bool,
    start: u64,
}

macro_rules! run {
    ($m:ident, $case:expr, $ops:expr) => {{
        let case: Case = $case;
        let ops: &[Op] = $ops;
        let mut trace: Vec<String> = Vec::new();
        let mut bits: Vec<u32> = Vec::new();
        let play = $m::Play::default()
            .decide(if case.per_block {
                $m::Decide::PerBlock
            } else {
                $m::Decide::PerFrame
            })
            .switch(if case.cut {
                $m::Switch::Cut
            } else {
                $m::Switch::Crossfade
            })
            .lanes(if case.one_lane {
                $m::Lanes::One
            } else {
                $m::Lanes::Two
            });
        let config = $m::Config {
            seconds: case.seconds,
            start: $m::Place {
                frame: case.start,
                looped: None,
            },
            fade: $m::Fade {
                frames: Some(case.fade),
                curve: if case.smooth {
                    $m::FadeCurve::Smooth
                } else {
                    $m::FadeCurve::Linear
                },
            },
            play,
        };
        let src = Twin::<$m::Info> {
            src: case.src,
            _of: std::marker::PhantomData,
        };
        match $m::stream(src, config) {
            Err(e) => trace.push(format!("stream: {e:?}")),
            Ok((mut reader, mut feeder)) => {
                let looped = |l: Option<(u64, u64)>| l.and_then(|(a, b)| $m::Loop::new(a, b));
                let mut outs = vec![vec![0.0f32; 512]; case.src.channels];
                for op in ops {
                    match *op {
                        Op::Fill(k) => {
                            for _ in 0..k {
                                trace.push(format!("fill {:?}", feeder.fill()));
                            }
                        }
                        Op::Read(n) => {
                            let mut slices: Vec<&mut [f32]> =
                                outs.iter_mut().map(|o| &mut o[..n]).collect();
                            let block = reader.read(&mut slices);
                            trace.push(format!("read {} {:?}", block.played, block.state));
                            for s in &slices {
                                bits.extend(s.iter().map(|x| x.to_bits()));
                            }
                        }
                        Op::Seek(frame, l) => {
                            let to = $m::Place {
                                frame,
                                looped: looped(l),
                            };
                            trace.push(format!("seek {:?}", reader.seek(to)));
                        }
                        Op::FeederSeek(frame) => {
                            let to = $m::Place {
                                frame,
                                looped: None,
                            };
                            trace.push(format!("feeder seek {:?}", feeder.seek(to)));
                        }
                        Op::SetLoop(l) => {
                            trace.push(format!("loop {:?}", reader.try_set_loop(looped(l))));
                        }
                        Op::Prepare(frame) => {
                            let at = $m::Place {
                                frame,
                                looped: None,
                            };
                            trace.push(format!("prepare {:?}", reader.prepare(at)));
                        }
                        Op::FaultAt(frame) => {
                            trace.push(format!(
                                "fault {:?}",
                                feeder.fault_at(frame, $m::Fault::Read)
                            ));
                        }
                        Op::FaultAtClock(clock) => {
                            feeder.fault_at_clock(clock, $m::Fault::Read);
                        }
                        Op::Retry => feeder.retry(),
                    }
                    trace.push(format!(
                        "  clock {} state {:?} ready {} buffered {:?} {:?}",
                        reader.clock(),
                        reader.state(),
                        reader.is_ready(),
                        reader.buffered(),
                        reader.counters()
                    ));
                }
            }
        }
        (trace, bits)
    }};
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

fn random_case(rng: &mut Rng) -> (Case, Vec<Op>) {
    let frames = 200 + rng.below(3_000);
    let src = Src {
        seed: rng.next(),
        channels: 1 + rng.below(2) as usize,
        frames,
        preferred: [1, 7, 16, 64, 200][rng.below(5) as usize],
        bad: rng.chance(15).then(|| rng.below(frames)),
    };
    let case = Case {
        src,
        seconds: [0.02, 0.05, 0.1, 0.4][rng.below(4) as usize],
        fade: [1, 2, 4, 16, 64][rng.below(5) as usize],
        smooth: rng.chance(50),
        per_block: rng.chance(60),
        cut: rng.chance(50),
        one_lane: rng.chance(50),
        start: if rng.chance(70) { 0 } else { rng.below(frames) },
    };
    let place = |rng: &mut Rng| rng.below(frames + 2);
    let span = |rng: &mut Rng| {
        let a = rng.below(frames);
        (a, a + 1 + rng.below(frames - a + 1))
    };
    let mut ops = vec![Op::Fill(8)];
    for _ in 0..(20 + rng.below(200)) {
        let op = match rng.below(100) {
            0..=29 => Op::Fill(1 + rng.below(4) as u32),
            30..=79 => Op::Read([1, 3, 16, 64, 128, 256, 500][rng.below(7) as usize]),
            80..=84 => Op::Seek(place(rng), rng.chance(40).then(|| span(rng))),
            85..=86 => Op::FeederSeek(place(rng)),
            87..=89 => Op::SetLoop(rng.chance(80).then(|| span(rng))),
            90..=92 => Op::Prepare(place(rng)),
            93..=95 => Op::FaultAt(place(rng)),
            96..=97 => Op::FaultAtClock(rng.below(4_000)),
            _ => Op::Retry,
        };
        ops.push(op);
    }
    (case, ops)
}

#[test]
fn the_plain_ring_plays_bit_for_bit_like_0_1() {
    let cases: u64 = std::env::var("TWIN_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400);
    let mut rng = Rng(0x005e_ed0f_7a1e);
    let mut blocks = 0usize;
    for i in 0..cases {
        let (case, ops) = random_case(&mut rng);
        let (new_trace, new_bits) = run!(new, case, &ops);
        let (old_trace, old_bits) = run!(old, case, &ops);
        if new_trace != old_trace || new_bits != old_bits {
            let at = new_trace
                .iter()
                .zip(&old_trace)
                .position(|(a, b)| a != b)
                .unwrap_or(new_trace.len().min(old_trace.len()));
            let sample = new_bits.iter().zip(&old_bits).position(|(a, b)| a != b);
            panic!(
                "case {i} differs: {case:?}\nfirst trace difference at line {at}:\n  new: {:?}\n  old: {:?}\nfirst sample difference: {sample:?}\nops: {ops:?}",
                new_trace.get(at),
                old_trace.get(at)
            );
        }
        blocks += new_trace.iter().filter(|l| l.starts_with("read ")).count();
    }
    println!("{cases} cases, {blocks} blocks compared");
    assert!(
        blocks > cases as usize * 10,
        "only {blocks} blocks compared"
    );
}
