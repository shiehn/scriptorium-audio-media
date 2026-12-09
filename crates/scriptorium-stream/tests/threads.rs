//! Both halves on their own threads. Also runs under Miri.
#![cfg(not(target_family = "wasm"))]

use scriptorium_stream::*;
use std::thread;

const FRAMES: u64 = if cfg!(miri) { 600 } else { 200_000 };

/// Channel 0 is the frame number plus one. Channel 1 is 1.0.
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

fn start() -> (Reader, thread::JoinHandle<()>) {
    let config = Config {
        seconds: 0.1,
        ..Config::default()
    };
    let (reader, mut feeder) = stream(Ramp, config).unwrap();
    let thread = thread::spawn(move || {
        while !feeder.reader_gone() {
            if feeder.fill().unwrap().again != Again::Now {
                thread::yield_now();
            }
        }
    });
    (reader, thread)
}

#[test]
fn a_patient_reader_gets_every_frame() {
    let (mut reader, feeding) = start();
    let mut next = 0;
    while next < FRAMES {
        // One block of 8 and the 5 frames of the fade must be in hand.
        let hand = (reader.buffered() * 1000.0).round() as u64;
        if !reader.is_ready() || hand < (FRAMES - next).min(13) {
            thread::yield_now();
            continue;
        }
        let (mut a, mut b) = ([0.0f32; 8], [0.0f32; 8]);
        let played = reader.read(&mut [&mut a[..], &mut b[..]]).played;
        for (a, b) in a.iter().zip(b).take(played) {
            next += 1;
            assert_eq!((*a, b), (next as f32, 1.0));
        }
    }
    assert_eq!(reader.state(), State::Ended);
    assert_eq!(reader.counters(), Counters::default());
    drop(reader);
    feeding.join().unwrap();
}

#[test]
fn a_hasty_reader_never_hears_a_wrong_frame() {
    let (mut reader, feeding) = start();
    let mut seeks = if cfg!(miri) { 4 } else { 2000 };
    let mut reads = 0u64;
    while seeks > 0 {
        let position = reader.position();
        let (mut a, mut b) = ([0.0f32], [0.0f32]);
        reader.read(&mut [&mut a[..], &mut b[..]]);
        // After `paused` there is no tail, so only this frame can be heard.
        assert!(b[0] == 0.0 || a[0] == (position + 1) as f32 * b[0]);
        reads += 1;
        if reads.is_multiple_of(16) {
            thread::yield_now();
        }
        if reads.is_multiple_of(97) || reader.state() == State::Ended {
            seeks -= 1;
            let to = Place {
                frame: reads * 7919 % FRAMES,
                looped: None,
            };
            reader
                .prepare(Place {
                    frame: to.frame / 2,
                    looped: None,
                })
                .unwrap();
            reader.paused();
            reader.seek(to).unwrap();
        }
    }
    drop(reader);
    feeding.join().unwrap();
}

#[test]
fn both_halves_dropped_at_once_leave_nothing() {
    for _ in 0..if cfg!(miri) { 10 } else { 1000 } {
        let config = Config {
            seconds: 0.1,
            ..Config::default()
        };
        let (reader, feeder) = stream(Ramp, config).unwrap();
        let other = thread::spawn(move || drop(reader));
        drop(feeder);
        other.join().unwrap();
    }
    // Other tests may have streams on the list for a moment.
    while collect() > 0 {
        thread::yield_now();
    }
}
