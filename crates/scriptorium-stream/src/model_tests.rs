//! Random commands, compared frame by frame with a simple model.
//!
//! Channel 0 holds the frame number plus one and channel 1 holds 1.0. So
//! channel 1 shows the gain, and channel 0 shows which frame is heard.

use crate::shared::{Kind, NONE, kind};
use crate::*;

const FRAMES: u64 = 700;
const F: u32 = 5; // 5 ms at 1 kHz

struct Ramp;

impl Frames for Ramp {
    fn info(&self) -> Info {
        Info {
            channels: 2,
            sample_rate: 1000.0,
            frames: FRAMES,
        }
    }
    fn preferred(&self) -> usize {
        16
    }
    fn read(&mut self, frame: u64, outs: &mut [&mut [f32]]) -> Result<(), StreamError> {
        for (i, o) in outs[0].iter_mut().enumerate() {
            *o = (frame + i as u64 + 1) as f32;
        }
        outs[1].fill(1.0);
        Ok(())
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) % n
    }
    fn looped(&mut self) -> Option<Loop> {
        let start = self.below(FRAMES - 1);
        let longest = [3, 60, FRAMES][self.below(3) as usize];
        let end = (start + 1 + self.below(longest)).min(FRAMES);
        if self.below(3) == 0 {
            None
        } else {
            Loop::new(start, end)
        }
    }
    fn place(&mut self) -> Place {
        Place {
            frame: self.below(FRAMES + 1),
            looped: self.looped(),
        }
    }
}

fn after(frame: u64, looped: Option<Loop>) -> u64 {
    match looped {
        Some(l) if frame + 1 == l.end() => l.start(),
        _ => (frame + 1).min(FRAMES),
    }
}

/// What should be heard.
struct Model {
    frame: u64,
    looped: Option<Loop>,
    /// The place that is fading out after an unprepared seek.
    old: (u64, Option<Loop>),
    /// Requested, but not heard yet.
    jump: Option<Place>,
    change: Option<Loop>,
    k: u32,
    /// The next frame may have any level: a cut, a pause or the file's end.
    free: bool,
    seen: [u32; 3],
}

impl Model {
    fn go(&mut self, to: Place) {
        (self.frame, self.looped) = (to.frame, to.looped);
    }

    /// Reads one frame and checks it.
    fn step(&mut self, reader: &mut Reader, offer: u64) -> [f32; 2] {
        let (takes, fresh, tail) = (reader.words.takes, reader.fresh, reader.tail);
        let (mut a, mut b) = ([0.0f32], [0.0f32]);
        reader.read(&mut [&mut a[..], &mut b[..]]);
        let (a, b) = (a[0], b[0]);
        let took = reader.words.takes != takes;
        let mut start = false;
        if took {
            assert_ne!(offer, NONE);
            match kind(offer) {
                Kind::Load => start = fresh,
                Kind::Jump => {
                    let to = self.jump.take().expect("no seek was asked for");
                    self.go(to);
                    start = true;
                    self.seen[0] += 1;
                }
                Kind::Splice => {
                    self.looped = self.change;
                    self.seen[1] += 1;
                }
                Kind::Prepared => panic!("only a seek may take a prepared place"),
            }
        }
        let in_tail = tail > 0 && !took;
        let heard = if in_tail { self.old.0 } else { self.frame };
        let k = (0..=F)
            .find(|&k| fade::gain(k, F, crate::FadeCurve::Smooth) == b)
            .expect("not a gain");
        if heard == FRAMES {
            assert_eq!(k, 0, "sound after the end");
        } else if start {
            assert!(k + 1 >= F, "a fresh start must be at full level");
        } else if !self.free {
            assert!(k.abs_diff(self.k) <= 1, "click: level {} to {k}", self.k);
        }
        let expected = if k == 0 { 0.0 } else { (heard + 1) as f32 * b };
        assert_eq!(a, expected, "wrong frame, expected {heard}");
        self.k = k;
        self.old.0 = after(self.old.0, self.old.1);
        self.frame = after(self.frame, self.looped);
        self.free = if in_tail {
            self.old.0 == FRAMES
        } else {
            self.frame == FRAMES
        };
        assert_eq!(reader.position(), self.frame);
        [a, b]
    }
}

type Pair = (Reader, Feeder<Ramp>);

fn pair() -> Pair {
    stream(
        Ramp,
        Config {
            seconds: 0.1,
            ..Config::default()
        },
    )
    .unwrap()
}

/// `stale`: the feeder often works from an old report. Otherwise a second
/// stream gets the same commands and reads whole blocks, with equal results.
fn run(seed: u64, stale: bool) -> ([u32; 3], Counters) {
    let mut rng = Rng(seed * 0x9e37_79b9 + 1);
    let mut one = pair();
    let mut blocks = pair();
    let mut m = Model {
        frame: 0,
        looped: None,
        old: (0, None),
        jump: None,
        change: None,
        k: 0,
        free: false,
        seen: [0; 3],
    };
    let mut prepared = Place::default();
    for _ in 0..400 {
        match rng.below(24) {
            0 | 1 => {
                let to = if rng.below(2) == 0 {
                    prepared
                } else {
                    rng.place()
                };
                let was = (m.frame, m.looped);
                let (live, ready) = (one.0.live, one.0.is_prepared(to));
                let how = one.0.seek(to).unwrap();
                let same = blocks.0.seek(to).unwrap() == how;
                assert!(stale || same, "block size matters");
                assert_eq!(how == Seek::Exact, ready);
                if live {
                    m.old = was;
                }
                if ready {
                    m.free = true;
                    m.seen[2] += 1;
                }
                m.go(to);
                (m.jump, m.change) = (None, None);
            }
            2 => {
                let to = rng.place();
                one.1.seek(to).unwrap();
                blocks.1.seek(to).unwrap();
                m.jump = Some(to);
            }
            c @ 3..=5 => {
                let looped = rng.looped();
                if c == 3 {
                    one.1.set_loop(looped).unwrap();
                    blocks.1.set_loop(looped).unwrap();
                } else {
                    one.0.set_loop(looped).unwrap();
                    blocks.0.set_loop(looped).unwrap();
                    if !one.0.live {
                        m.looped = looped;
                    }
                }
                match &mut m.jump {
                    Some(to) => to.looped = looped,
                    None => m.change = looped,
                }
            }
            6 | 7 => {
                prepared = rng.place();
                one.0.prepare(prepared).unwrap();
                blocks.0.prepare(prepared).unwrap();
            }
            8 => {
                one.0.paused();
                blocks.0.paused();
                m.free = true;
            }
            9..=16 => {
                one.1.stale = stale && rng.below(2) == 0;
                for _ in 0..rng.below(12) {
                    one.1.fill().unwrap();
                    blocks.1.fill().unwrap();
                }
                one.1.stale = false;
            }
            _ => {
                let n = 1 + rng.below(40) as usize;
                let (mut a, mut b) = (vec![0.0f32; n], vec![0.0f32; n]);
                if !stale {
                    blocks.0.read(&mut [&mut a[..], &mut b[..]]);
                }
                for i in 0..n {
                    let offer = one.1.open_offer();
                    let got = m.step(&mut one.0, offer);
                    assert!(stale || got == [a[i], b[i]], "block size matters");
                }
                assert!(stale || one.0.position() == blocks.0.position());
            }
        }
    }
    (m.seen, one.0.counters())
}

impl Feeder<Ramp> {
    fn open_offer(&self) -> u64 {
        self.peek_offer()
    }
}

fn run_many(stale: bool) {
    let seeds = if cfg!(miri) { 2 } else { 2000 };
    let (mut seen, mut late) = ([0; 3], 0);
    for seed in 1..=seeds {
        let (s, counters) = run(seed, stale);
        for (total, n) in seen.iter_mut().zip(s) {
            *total += n;
        }
        late += counters.late_events;
    }
    // The test is worth little if these never happen.
    if !cfg!(miri) {
        assert!(
            seen.iter().all(|&n| n > 100) && late > 100,
            "{seen:?}, {late} late"
        );
    }
}

#[test]
fn random_commands_match_the_model() {
    run_many(false);
}

#[test]
fn a_stale_report_never_makes_the_feeder_bold() {
    run_many(true);
}
