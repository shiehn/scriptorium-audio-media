//! `Reader::prefetch` is a hint and nothing more: a reader that calls it before
//! every `read` plays bit-identically, with the same `Block`s, state and
//! counters, to one that never calls it. The scenario is random but repeatable:
//! seeks from either half, loop changes, prepared places, pauses, faults and
//! retries, and a feeder that runs behind or stops, under every `Play` option.
//!
//! The mutant: built with `RUSTFLAGS="--cfg mutant_prefetch_advances"`,
//! `prefetch` moves the clock on, and this test must fail.

use scriptorium_stream::*;

const FRAMES: u64 = 1000;
const STEPS: usize = 3000;

/// Channel 0 is the frame number plus one, channel 1 minus half the frame
/// number. Frames from `open` on have not arrived; from `bad` on they fail.
struct Ramp {
    open: u64,
    bad: u64,
}

impl Frames for Ramp {
    fn info(&self) -> Info {
        Info {
            channels: 2,
            sample_rate: 1000.0,
            frames: FRAMES,
        }
    }
    fn preferred(&self) -> usize {
        13
    }
    fn read(&mut self, frame: u64, outs: &mut [&mut [f32]]) -> Result<(), StreamError> {
        let end = frame + outs[0].len() as u64;
        if end > self.bad {
            return Err(StreamError::Changed);
        }
        if end > self.open {
            return Err(StreamError::NotYet);
        }
        for (i, o) in outs[0].iter_mut().enumerate() {
            *o = (frame + i as u64 + 1) as f32;
        }
        for (i, o) in outs[1].iter_mut().enumerate() {
            *o = (frame + i as u64) as f32 * -0.5;
        }
        Ok(())
    }
}

/// xorshift64*: the same numbers on every platform.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn bits(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.bits() % n
    }
}

fn looped(rng: &mut Rng) -> Option<Loop> {
    if rng.below(3) == 0 {
        return None;
    }
    let a = rng.below(FRAMES);
    Loop::new(a, a + 1 + rng.below(FRAMES - a))
}

/// A place, now and then one past the end, which is refused.
fn place(rng: &mut Rng) -> Place {
    Place {
        frame: rng.below(FRAMES + 2),
        looped: looped(rng),
    }
}

struct Side {
    reader: Reader,
    feeder: Feeder<Ramp>,
}

fn side(config: Config) -> Side {
    let source = Ramp {
        open: 200,
        bad: u64::MAX,
    };
    let (reader, feeder) = stream(source, config).unwrap();
    Side { reader, feeder }
}

/// One block of `n` frames: what `read` returned and the samples' bits.
fn block(reader: &mut Reader, n: usize) -> (Block, Vec<u32>, Vec<u32>) {
    let (mut a, mut b) = (vec![9.0f32; n], vec![9.0f32; n]);
    let block = reader.read(&mut [&mut a[..], &mut b[..]]);
    let bits = |v: Vec<f32>| -> Vec<u32> { v.into_iter().map(f32::to_bits).collect() };
    (block, bits(a), bits(b))
}

/// Everything a reader shows is the same.
fn same(a: &Reader, b: &Reader, n: usize, step: usize) {
    assert_eq!(a.counters(), b.counters(), "counters, step {step}");
    assert_eq!(a.state(), b.state(), "state, step {step}");
    assert_eq!(a.position(), b.position(), "position, step {step}");
    assert_eq!(a.clock(), b.clock(), "clock, step {step}");
    assert_eq!(a.is_ready(), b.is_ready(), "is_ready, step {step}");
    assert_eq!(
        a.is_ready_for(n),
        b.is_ready_for(n),
        "is_ready_for, step {step}"
    );
    assert_eq!(
        a.buffered().to_bits(),
        b.buffered().to_bits(),
        "buffered, step {step}"
    );
    assert_eq!(
        a.fullness().to_bits(),
        b.fullness().to_bits(),
        "fullness, step {step}"
    );
}

/// One scenario. Returns the frames heard and those faded.
fn run(play: Play, curve: FadeCurve, seed: u64) -> (u64, u64) {
    let config = Config {
        seconds: 0.1,
        start: Place {
            frame: 0,
            looped: Loop::new(100, 400),
        },
        fade: Fade {
            frames: None,
            curve,
        },
        play,
    };
    let mut rng = Rng::new(seed);
    let (mut plain, mut hinted) = (side(config), side(config));
    let mut heard = 0;
    for step in 0..STEPS {
        match rng.below(40) {
            0 => {
                let to = place(&mut rng);
                assert_eq!(plain.reader.seek(to), hinted.reader.seek(to), "step {step}");
            }
            1 => {
                let to = place(&mut rng);
                assert_eq!(plain.feeder.seek(to), hinted.feeder.seek(to), "step {step}");
            }
            2 => {
                let l = looped(&mut rng);
                assert_eq!(
                    plain.reader.set_loop(l),
                    hinted.reader.set_loop(l),
                    "step {step}"
                );
            }
            3 => {
                let l = looped(&mut rng);
                assert_eq!(
                    plain.feeder.set_loop(l),
                    hinted.feeder.set_loop(l),
                    "step {step}"
                );
            }
            4 => {
                let at = place(&mut rng);
                assert_eq!(
                    plain.reader.prepare(at),
                    hinted.reader.prepare(at),
                    "step {step}"
                );
            }
            5 => {
                plain.reader.paused();
                hinted.reader.paused();
            }
            6 | 7 => {
                // The source runs ahead, falls behind, or stops without warning.
                let open = rng.below(2 * FRAMES);
                plain.feeder.source_mut().open = open;
                hinted.feeder.source_mut().open = open;
            }
            8 => {
                // A fault, or an earlier one.
                let bad = rng.below(FRAMES);
                for s in [&mut plain, &mut hinted] {
                    let source = s.feeder.source_mut();
                    source.bad = source.bad.min(bad);
                }
            }
            9 | 10 => {
                // The fault goes away, and both feeders try again. Both halves
                // are looked at: `source_mut` wakes a feeder, so a look on one
                // half only would let the two halves' `fill` results part.
                let plain_bad = plain.feeder.source_mut().bad;
                let hinted_bad = hinted.feeder.source_mut().bad;
                assert_eq!(plain_bad, hinted_bad, "the sources, step {step}");
                if plain_bad != u64::MAX {
                    for s in [&mut plain, &mut hinted] {
                        s.feeder.source_mut().bad = u64::MAX;
                        s.feeder.retry();
                    }
                }
            }
            _ => {}
        }
        // The feeder may run behind: from no fill to a few.
        for _ in 0..rng.below(6) {
            let (a, b) = (plain.feeder.fill(), hinted.feeder.fill());
            assert_eq!(a.is_ok(), b.is_ok(), "fill, step {step}");
            if let (Ok(a), Ok(b)) = (a, b) {
                assert_eq!(a.again == Again::Now, b.again == Again::Now, "step {step}");
            }
        }
        let n = 1 + rng.below(48) as usize;
        let mut sizes = [0usize; 3];
        for size in &mut sizes {
            *size = match rng.below(5) {
                0 => 0,
                1 => n,
                2 => 3 * n,
                3 => 128,
                _ => usize::MAX,
            };
        }
        // At least one hint before every read, sometimes more.
        for &frames in &sizes[..1 + rng.below(3) as usize] {
            hinted.reader.prefetch(frames);
        }
        let (a, b) = (block(&mut plain.reader, n), block(&mut hinted.reader, n));
        assert_eq!(a, b, "the block, step {step}");
        same(&plain.reader, &hinted.reader, n, step);
        heard += a.0.played as u64;
    }
    (heard, plain.reader.counters().faded_frames)
}

#[test]
fn prefetch_leaves_every_read_bit_identical() {
    let mut faded = 0;
    for decide in [Decide::PerFrame, Decide::PerBlock] {
        for switch in [Switch::Crossfade, Switch::Cut] {
            for lanes in [Lanes::Two, Lanes::One] {
                let play = Play::default().decide(decide).switch(switch).lanes(lanes);
                for seed in 1..=3u64 {
                    let curve = if seed == 2 {
                        FadeCurve::Linear
                    } else {
                        FadeCurve::Smooth
                    };
                    let (heard, f) = run(play, curve, seed);
                    assert!(heard > 0, "{play:?}, seed {seed}: nothing was heard");
                    faded += f;
                }
            }
        }
    }
    assert!(faded > 0, "the scenarios include fades");
}
