//! Measures the two speed targets. Run it with `--release`.

use scriptorium_codec::{SampleFormat, encode_wav};
use scriptorium_stream::{Again, Config, DEFAULT_READ_BYTES, FileFrames, FsSource, Place, stream};
use std::error::Error;
use std::hint::black_box;
use std::time::{Duration, Instant};

const BLOCK: usize = 128;

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::temp_dir().join(format!("scriptorium-speed-{}.wav", std::process::id()));
    let side: Vec<f32> = (0..48_000 * 20)
        .map(|i| (i % 480) as f32 / 480.0 - 0.5)
        .collect();
    std::fs::write(
        &path,
        encode_wav(&[&side[..], &side[..]], 48_000, SampleFormat::I24)?,
    )?;
    let open = |seconds| -> Result<_, Box<dyn Error>> {
        let file = FsSource::open(&path)?;
        let source = FileFrames::open(file, 2, DEFAULT_READ_BYTES).map_err(|(_, e)| e)?;
        Ok(stream(
            source,
            Config {
                seconds,
                start: Place::default(),
                ..Config::default()
            },
        )?)
    };
    let (mut left, mut right) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);

    // Reading: from a full buffer of 10 seconds, never near its end.
    let (mut time, mut frames) = (Duration::ZERO, 0);
    for _ in 0..20 {
        let (mut reader, mut feeder) = open(10.0)?;
        while feeder.fill()?.again == Again::Now {}
        let start = Instant::now();
        for _ in 0..3000 {
            reader.read(&mut [&mut left[..], &mut right[..]]);
            black_box((&left, &right));
        }
        time += start.elapsed();
        frames += 3000 * BLOCK;
        assert_eq!(reader.counters(), Default::default());
    }
    let each = time.as_secs_f64() * 1e9 / frames as f64;
    println!("read: {each:.3} ns per stereo frame (target: 1)");

    // Feeding: 100 streams for 18 seconds of audio. Only the feeder is timed.
    let mut streams = (0..100).map(|_| open(1.0)).collect::<Result<Vec<_>, _>>()?;
    let mut time = Duration::ZERO;
    let blocks = 18 * 48_000 / BLOCK;
    for block in 0..blocks {
        if block % 4 == 0 {
            let start = Instant::now();
            for (_, feeder) in &mut streams {
                while feeder.need().again == Again::Now {
                    feeder.fill()?;
                }
            }
            time += start.elapsed();
        }
        for (reader, _) in &mut streams {
            reader.read(&mut [&mut left[..], &mut right[..]]);
        }
    }
    let late: u64 = streams.iter().map(|(r, _)| r.counters().late_events).sum();
    println!(
        "feed: {:.2} % of one core (target: 10), {late} late",
        time.as_secs_f64() / 0.18
    );
    drop(streams);
    std::fs::remove_file(&path)?;
    Ok(())
}
