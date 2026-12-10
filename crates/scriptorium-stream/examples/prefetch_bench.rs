//! The cost of one `Reader::prefetch(128)` on a warm reader, reported and not
//! asserted.
//!
//! One looping stereo stream at 48 kHz, loaded and read once so that its
//! memory is warm. It times batches of calls and prints the nanoseconds per
//! call at p50 and p99 over the batches: a handful on x86_64 and aarch64, next
//! to nothing where the hint is a no-op.
//!
//!   cargo run --release -p scriptorium-stream --example prefetch_bench -- [batches]

use scriptorium_stream::{Config, Frames, Info, Loop, Place, StreamError, stream};
use std::hint::black_box;
use std::time::Instant;

const RATE: f64 = 48_000.0;
const BLOCK: usize = 128;
const FILE: u64 = 4 * 48_000;
/// Calls per timed batch.
const CALLS: usize = 10_000;

struct Tone;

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
                let x = (frame + i as u64 + 7 * c as u64) % 1_000;
                *s = x as f32 / 1_000.0 - 0.5;
            }
        }
        Ok(())
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

fn main() {
    let batches: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000)
        .max(1);
    let config = Config {
        seconds: 0.5,
        start: Place {
            frame: 0,
            looped: Loop::new(0, FILE),
        },
        ..Config::default()
    };
    let (mut reader, mut feeder) = stream(Tone, config).expect("a stream");
    for _ in 0..1_000 {
        if reader.is_ready_for(BLOCK) {
            break;
        }
        feeder.fill().expect("a fill");
    }
    // Warm: one block read, and the lane topped up.
    let (mut left, mut right) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
    let block = reader.read(&mut [&mut left[..], &mut right[..]]);
    black_box((&left, &right, block));
    feeder.fill().expect("a fill");

    let mut per_call = Vec::with_capacity(batches);
    for _ in 0..batches {
        let start = Instant::now();
        for _ in 0..CALLS {
            reader.prefetch(black_box(BLOCK));
        }
        per_call.push(start.elapsed().as_nanos() as f64 / CALLS as f64);
    }
    per_call.sort_unstable_by(f64::total_cmp);
    println!(
        "PREFETCH frames={BLOCK} batches={batches} calls={CALLS} ns_per_call p50={:.2} p99={:.2}",
        percentile(&per_call, 0.5),
        percentile(&per_call, 0.99)
    );
}
