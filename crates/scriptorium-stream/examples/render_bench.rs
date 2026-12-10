//! The render bench behind CI's regression guard.
//!
//! Eight looping stereo streams at 48 kHz, read in 128-frame blocks paced to
//! real time, with one feeder thread keeping them loaded (as an engine does).
//! It times each block's eight reads and prints p50 and p99 in nanoseconds.
//! In the same run it times a plain `memcpy` of the same spans, from memory of
//! the same size, so a guard can compare the ratio when the runner's speed
//! varies.
//!
//!   cargo run --release -p scriptorium-stream --example render_bench -- [seconds] [voices]

use scriptorium_stream::{
    Again, Config, Decide, Fade, FadeCurve, Frames, Info, Lanes, Loop, Place, Play, Reader,
    StreamError, Switch, stream,
};
use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const RATE: f64 = 48_000.0;
const BLOCK: usize = 128;
const FILE: u64 = 4 * 48_000;

struct Tone(u64);

impl Frames for Tone {
    fn info(&self) -> Info {
        Info {
            channels: 2,
            sample_rate: RATE,
            frames: FILE,
        }
    }
    fn preferred(&self) -> usize {
        4_096
    }
    fn read(&mut self, frame: u64, outs: &mut [&mut [f32]]) -> Result<(), StreamError> {
        for (c, out) in outs.iter_mut().enumerate() {
            for (i, s) in out.iter_mut().enumerate() {
                let x = (frame + i as u64).wrapping_mul(self.0 + c as u64 + 1) % 1_000;
                *s = x as f32 / 1_000.0 - 0.5;
            }
        }
        Ok(())
    }
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

fn main() {
    let mut args = std::env::args().skip(1);
    let seconds: f64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(10.0);
    let voices: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(8);

    let play = Play::default()
        .decide(Decide::PerBlock)
        .switch(Switch::Cut)
        .lanes(Lanes::One);
    let mut readers: Vec<Reader> = Vec::new();
    let mut feeders = Vec::new();
    for v in 0..voices {
        let config = Config {
            seconds: 0.5,
            start: Place {
                frame: 0,
                looped: Loop::new(0, FILE),
            },
            fade: Fade {
                frames: Some(64),
                curve: FadeCurve::Linear,
            },
            play,
        };
        let (reader, feeder) = stream(Tone(v as u64), config).expect("a stream");
        readers.push(reader);
        feeders.push(feeder);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let halt = Arc::clone(&stop);
    let feeding = std::thread::spawn(move || {
        while !halt.load(Ordering::Relaxed) {
            let mut busy = false;
            for f in &mut feeders {
                busy |= f.fill().map(|n| n.again == Again::Now).unwrap_or(false);
            }
            if !busy {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    });
    while !readers.iter().all(|r| r.is_ready_for(BLOCK)) {
        std::thread::sleep(Duration::from_millis(5));
    }

    // The reference: the same spans copied from memory of a lane's size.
    let lane = vec![0.25f32; voices * 2 * (RATE as usize / 2)];
    let mut out = vec![[0.0f32; BLOCK]; 2];
    let period = Duration::from_secs_f64(BLOCK as f64 / RATE);
    let blocks = (seconds * RATE / BLOCK as f64) as usize;
    let mut render = Vec::with_capacity(blocks);
    let mut copy = Vec::with_capacity(blocks);
    let mut silent = 0usize;
    let mut next = Instant::now();
    for b in 0..blocks {
        let start = Instant::now();
        for r in &mut readers {
            let [l, rt] = &mut out[..] else {
                unreachable!()
            };
            let block = r.read(&mut [&mut l[..], &mut rt[..]]);
            silent += BLOCK - block.played.min(BLOCK);
            black_box(&out);
        }
        render.push(start.elapsed().as_nanos() as u64);

        let at = (b * BLOCK) % (lane.len() / (voices * 2) - BLOCK);
        let start = Instant::now();
        for v in 0..voices {
            for c in 0..2 {
                let row = (v * 2 + c) * (lane.len() / (voices * 2));
                out[c].copy_from_slice(&lane[row + at..row + at + BLOCK]);
                black_box(&out);
            }
        }
        copy.push(start.elapsed().as_nanos() as u64);

        next += period;
        while Instant::now() < next {
            std::hint::spin_loop();
        }
    }
    stop.store(true, Ordering::Relaxed);
    feeding.join().expect("the feeder thread");

    render.sort_unstable();
    copy.sort_unstable();
    let (r50, r99) = (percentile(&render, 0.5), percentile(&render, 0.99));
    let (c50, c99) = (
        percentile(&copy, 0.5).max(1),
        percentile(&copy, 0.99).max(1),
    );
    println!(
        "GUARD voices={voices} blocks={blocks} render_ns p50={r50} p99={r99} memcpy_ns p50={c50} p99={c99} ratio p50={:.2} p99={:.2} silent_frames={silent}",
        r50 as f64 / c50 as f64,
        r99 as f64 / c99 as f64
    );
}
