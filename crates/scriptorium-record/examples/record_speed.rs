//! Measures the tap, and several takes at once.
//!
//! `cargo run --release --example record_speed -- <folder on the disk to measure> [takes, 8] [seconds at risk, 1]`
use scriptorium_record::{Disk, Ended, Origin, Step, TakeOptions, start};
use std::{error::Error, hint::black_box, path::PathBuf, time::Duration, time::Instant};

const SECONDS: usize = 10;

fn main() -> Result<(), Box<dyn Error>> {
    let folder = std::env::args_os()
        .nth(1)
        .map_or_else(std::env::temp_dir, PathBuf::from);
    let number = |n, or| std::env::args().nth(n).map_or(Ok(or), |a| a.parse::<u64>());
    let (count, at_risk) = (number(2, 8)?, number(3, 1)?);
    let origin = Origin(*b"speed-example-01");
    let block = [[0.25_f32; 128]; 2];
    let blocks = SECONDS * 48_000 / 128;

    let mut options = TakeOptions::new(&folder, "speed", origin, 2, 48_000);
    options.buffer = Duration::from_secs(30);
    options.at_risk = Duration::from_secs(at_risk);
    let mut takes = Vec::new();
    for _ in 0..count {
        takes.push(start(Disk, &options)?);
    }

    // The first take's buffer is filled in one go: the tap alone.
    let clock = Instant::now();
    for _ in 0..blocks {
        let _ = black_box(takes[0].0.push(black_box(&block)));
    }
    let each = clock.elapsed().as_nanos() as f64 / (blocks * 128) as f64;
    println!("tap: {each:.2} ns per stereo frame (goal: 2)");

    for (tap, _) in &mut takes[1..] {
        for _ in 0..blocks {
            let _ = tap.push(&block);
        }
    }
    let clock = Instant::now();
    for (tap, _) in &mut takes {
        tap.end(Ended::Normal);
    }
    let mut open = takes.len();
    while open > 0 {
        open = 0;
        for (_, writer) in &mut takes {
            match writer.poll() {
                Step::Finished(_) => {}
                Step::Unfinished(error) => return Err(error.into()),
                _ => open += 1,
            }
        }
    }
    let share = clock.elapsed().as_secs_f64() / SECONDS as f64 * 100.0;
    println!(
        "{count} takes, {at_risk} s at risk: {share:.1} % of real time, waiting for the disk included"
    );
    println!("for processor time alone, run this under `time`");

    for (_, writer) in &mut takes {
        if let Step::Finished(report) = writer.poll() {
            report.acknowledge(&Disk)?;
            std::fs::remove_file(&report.path)?;
        }
    }
    Ok(())
}
