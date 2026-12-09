//! The reader, set to per-block decisions, a linear fade, a cut and one lane,
//! against a reference model of the per-block rules: a plain state machine
//! written from the rules alone. Over many random scripts of block sizes,
//! loading limits, switches and faults, both must give the same samples, bit
//! for bit, the same clock and the same counters.

use scriptorium_stream::{
    Again, Config, Decide, Fade, FadeCurve, Fault, Feeder, Frames, Info, Lanes, Place, Play,
    Reader, StreamError, Switch, stream,
};

const RATE: f64 = 1_000.0;
const FRAMES: u64 = 3_000;
const F: u64 = 8;
const SECONDS: f64 = 0.1; // a ring of 100 frames

/// File frame `f` holds `f + 1`.
fn value(f: u64) -> f32 {
    (f + 1) as f32
}

struct Ramp;

impl Frames for Ramp {
    fn info(&self) -> Info {
        Info {
            channels: 1,
            sample_rate: RATE,
            frames: FRAMES,
        }
    }
    fn preferred(&self) -> usize {
        1
    }
    fn read(&mut self, frame: u64, outs: &mut [&mut [f32]]) -> Result<(), StreamError> {
        for out in outs.iter_mut() {
            for (i, s) in out.iter_mut().enumerate() {
                *s = value(frame + i as u64);
            }
        }
        Ok(())
    }
}

// ---------- The reference model ----------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Env {
    Up { from: u64, g0: f32 },
    Down { end: u64, len: u64, g0: f32 },
    Silent,
    Fresh,
}

impl Env {
    fn gain(&self, f: u64) -> f32 {
        match *self {
            Env::Up { from, g0 } => (g0 + (f.saturating_sub(from) + 1) as f32 / F as f32).min(1.0),
            Env::Down { end, len, g0 } => {
                if f >= end {
                    0.0
                } else if f + len < end {
                    g0
                } else {
                    g0 * (end - f) as f32 / len as f32
                }
            }
            Env::Silent | Env::Fresh => 0.0,
        }
    }
}

#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
struct Counts {
    late_blocks: u64,
    silenced_frames: u64,
    faults: u64,
}

/// One stream in plan time: frame `t` of the place is file frame `base + t`.
struct Model {
    base: u64,
    frames: u64,
    read: u64,
    env: Env,
    counts: Counts,
    fault_counted: bool,
}

impl Model {
    fn new() -> Model {
        Model {
            base: 0,
            frames: FRAMES,
            read: 0,
            env: Env::Fresh,
            counts: Counts::default(),
            fault_counted: false,
        }
    }

    fn switch(&mut self, frame: u64) {
        self.base = frame;
        self.frames = FRAMES - frame;
        self.read = 0;
        self.env = Env::Fresh;
    }

    /// One block. `loaded` is the frames loaded ahead of the read position; `fault` a plan time.
    fn block(&mut self, loaded: u64, fault: Option<u64>, out: &mut [f32]) {
        let n = out.len() as u64;
        let r = self.read;
        let to_end = self.frames.saturating_sub(r);
        let fault = fault.unwrap_or(u64::MAX);
        let to_stop = to_end.min(fault.saturating_sub(r));
        let have = loaded.min(to_stop);
        if have < (n + F).min(to_stop) {
            self.counts.late_blocks += 1;
        }
        let normal = have >= (n + F).min(to_end) && have > 0;
        self.env = match self.env {
            Env::Up { .. } if !normal => {
                let g0 = self.env.gain(r.saturating_sub(1)).min(1.0);
                Env::Down {
                    end: r + have,
                    len: have.min(F),
                    g0,
                }
            }
            Env::Down { end, len, g0 } if end > r + have => Env::Down {
                end: r + have,
                len: len.min(have),
                g0,
            },
            Env::Down { end, .. } if end <= r => {
                if normal {
                    Env::Up { from: r, g0: 0.0 }
                } else {
                    Env::Silent
                }
            }
            Env::Silent if normal => Env::Up { from: r, g0: 0.0 },
            Env::Fresh if normal => Env::Up { from: r, g0: 1.0 },
            Env::Fresh => Env::Silent,
            e => e,
        };
        let m = have.min(n) as usize;
        for (i, o) in out.iter_mut().enumerate() {
            let f = r + i as u64;
            let g = self.env.gain(f);
            *o = if i < m && g > 0.0 {
                if g >= 1.0 {
                    value(self.base + f)
                } else {
                    value(self.base + f) * g
                }
            } else {
                0.0
            };
        }
        let audible = match self.env {
            Env::Silent | Env::Fresh => 0,
            Env::Down { end, .. } => end.saturating_sub(r).min(m as u64),
            Env::Up { .. } => m as u64,
        };
        self.counts.silenced_frames += to_end.min(n).saturating_sub(audible);
        if !self.fault_counted && fault != u64::MAX && r + n >= fault && fault < self.frames {
            self.fault_counted = true;
            self.counts.faults += 1;
        }
        if matches!(self.env, Env::Down { end, .. } if end <= r + n) {
            self.env = Env::Silent;
        }
        self.read = (r + n).min(self.frames);
    }
}

// ---------- The comparison ----------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn fill(feeder: &mut Feeder<Ramp>) {
    for _ in 0..100_000 {
        match feeder.fill() {
            Ok(need) if need.again == Again::Now => {}
            Ok(_) | Err(_) => return,
        }
    }
    panic!("fill never settled");
}

fn app() -> Config {
    Config {
        seconds: SECONDS,
        fade: Fade {
            frames: Some(F as u32),
            curve: FadeCurve::Linear,
        },
        play: Play::default()
            .decide(Decide::PerBlock)
            .switch(Switch::Cut)
            .lanes(Lanes::One),
        ..Config::default()
    }
}

/// Runs one script and returns the first difference, if any.
fn run(seed: u64, steps: usize) -> Result<(), String> {
    let trace = std::env::var_os("TRACE_SEED").is_some_and(|v| v == format!("{seed:#x}").as_str());
    let mut rng = Rng(seed | 1);
    let (mut reader, mut feeder): (Reader, Feeder<Ramp>) = stream(Ramp, app()).unwrap();
    let mut model = Model::new();
    let mut fault_file: Option<u64> = None;
    let mut limit: u64 = rng.below(200);
    let cap = (SECONDS * RATE).ceil() as u64;
    // Frames written so far into the place being played: a lower limit later unloads nothing.
    let mut written: u64 = 0;
    for step in 0..steps {
        let what = rng.below(100);
        let mut action = "none";
        // A fault lasts until `retry`, so a script seeks only before its fault.
        if what < 4 && step > 0 && fault_file.is_none() {
            let frame = rng.below(FRAMES - 200);
            reader
                .seek(Place {
                    frame,
                    looped: None,
                })
                .map_err(|e| format!("seek: {e:?}"))?;
            model.switch(frame);
            limit = rng.below(150);
            written = 0;
            action = "seek";
        } else if what < 6 && fault_file.is_none() {
            let k = model.base + model.read + rng.below(120);
            if k < FRAMES {
                feeder
                    .fault_at(k, Fault::Read)
                    .map_err(|e| format!("fault_at: {e:?}"))?;
                fault_file = Some(k);
                action = "fault_at";
            }
        } else if what < 40 {
            limit = model.read + rng.below(200);
            action = "limit";
        }
        feeder.hold(Some(limit));
        fill(&mut feeder);
        let n = 1 + rng.below(40) as usize;
        let t = model.read;
        let fault_plan = fault_file.and_then(|k| k.checked_sub(model.base));
        let stop = fault_plan.unwrap_or(u64::MAX);
        written = written.max(limit.min(t + cap).min(model.frames).min(stop));
        let loaded = written.min(stop).saturating_sub(t);
        let mut want = vec![0.0f32; n];
        model.block(loaded, fault_plan, &mut want);
        let ready = reader.is_ready_for(n);
        if trace {
            println!(
                "step {step} [{action}] limit {limit} n {n} t {t} written {written} loaded {loaded} ready {ready} state {:?} model env {:?}",
                reader.state(),
                model.env
            );
        }
        let mut got = vec![f32::NAN; n];
        reader.read(&mut [&mut got[..]]);
        let same = want
            .iter()
            .zip(&got)
            .all(|(a, b)| a.to_bits() == b.to_bits());
        if !same {
            return Err(format!(
                "[{action}] seed {seed:#x}, step {step}, block of {n} at plan time {t} (base {}, loaded {loaded}, \
                 fault {fault_plan:?}, reader ready {ready}, state after {:?}):\n want {want:?}\n got  {got:?}",
                model.base,
                reader.state()
            ));
        }
        if reader.clock() != model.read {
            return Err(format!(
                "[{action}] seed {seed:#x}, step {step}: clock {} against {}",
                reader.clock(),
                model.read
            ));
        }
    }
    let c = reader.counters();
    let got = Counts {
        late_blocks: c.late_blocks,
        silenced_frames: c.silenced_frames,
        faults: c.faults,
    };
    if got != model.counts {
        return Err(format!(
            "[counters] seed {seed:#x}: counters {got:?} against {:?}",
            model.counts
        ));
    }
    Ok(())
}

#[test]
fn the_reader_matches_the_reference_model_sample_for_sample() {
    let scripts = if cfg!(miri) { 4 } else { 2_000 };
    let mut failures = Vec::new();
    for i in 0..scripts {
        if let Err(e) = run(
            0x9e37_79b9_7f4a_7c15 ^ (i as u64).wrapping_mul(0x2545_f491_4f6c_dd1d),
            80,
        ) {
            failures.push(e);
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {scripts} scripts differ; the first:\n{}",
        failures.len(),
        failures[0]
    );
}

#[test]
#[ignore = "a diagnostic"]
fn trace_one() {
    let seed = u64::from_str_radix(
        std::env::var("TRACE_SEED")
            .unwrap()
            .trim_start_matches("0x"),
        16,
    )
    .unwrap();
    println!("{:?}", run(seed, 80));
}
