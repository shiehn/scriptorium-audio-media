//! Behaviour through the public interface, on one thread.

use scriptorium_stream::*;
use std::time::Duration;

/// Channel 0 is the frame number plus one. Channel 1 is 1.0, so it shows the gain.
struct Ramp {
    frames: u64,
    step: usize,
    /// Frames from here on have not arrived.
    open: u64,
    /// Frames from here on cannot be read.
    bad: u64,
}

impl Frames for Ramp {
    fn info(&self) -> Info {
        Info {
            channels: 2,
            sample_rate: 1000.0,
            frames: self.frames,
        }
    }
    fn preferred(&self) -> usize {
        self.step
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
        outs[1].fill(1.0);
        Ok(())
    }
}

const F: usize = 5; // 5 ms at 1 kHz

fn ramp(frames: u64, step: usize) -> Ramp {
    Ramp {
        frames,
        step,
        open: u64::MAX,
        bad: u64::MAX,
    }
}

fn open(source: Ramp, start: Place) -> (Reader, Feeder<Ramp>) {
    stream(
        source,
        Config {
            seconds: 0.1,
            start,
            ..Config::default()
        },
    )
    .unwrap()
}

fn at(frame: u64) -> Place {
    Place {
        frame,
        looped: None,
    }
}

fn fill_all(feeder: &mut Feeder<Ramp>) {
    while feeder.need().again == Again::Now {
        feeder.fill().unwrap();
    }
}

/// Reads `n` frames in one block, as (frame number plus one times gain, gain).
fn take(reader: &mut Reader, n: usize) -> Vec<(f32, f32)> {
    let (mut a, mut b) = (vec![9.0f32; n], vec![9.0f32; n]);
    reader.read(&mut [&mut a[..], &mut b[..]]);
    a.into_iter().zip(b).collect()
}

/// Reads `n` frames in blocks of 8 and keeps the buffer full.
fn play(reader: &mut Reader, feeder: &mut Feeder<Ramp>, n: usize) -> Vec<(f32, f32)> {
    let mut heard = Vec::new();
    while heard.len() < n {
        fill_all(feeder);
        heard.extend(take(reader, 8.min(n - heard.len())));
    }
    heard
}

fn exact(frames: impl IntoIterator<Item = u64>) -> Vec<(f32, f32)> {
    frames.into_iter().map(|f| ((f + 1) as f32, 1.0)).collect()
}

fn gain(level: usize) -> f32 {
    let g = level as f32 / F as f32;
    g * g * (3.0 - 2.0 * g)
}

fn gains(heard: &[(f32, f32)]) -> Vec<f32> {
    heard.iter().map(|h| h.1).collect()
}

#[test]
fn whole_files_are_exact_up_to_the_last_frame() {
    for frames in [1, 2, 4, 5, 6, 8, 99, 100, 101, 1000] {
        let (mut reader, mut feeder) = open(ramp(frames, 16), at(0));
        fill_all(&mut feeder);
        assert!(reader.is_ready());
        assert_eq!(
            play(&mut reader, &mut feeder, frames as usize),
            exact(0..frames)
        );
        assert_eq!(reader.state(), State::Ended);
        assert_eq!(take(&mut reader, 3), vec![(0.0, 0.0); 3]);
        assert_eq!(reader.position(), frames);
        assert_eq!(reader.counters(), Counters::default());
    }
}

#[test]
fn an_empty_file_has_ended() {
    let (mut reader, mut feeder) = open(ramp(0, 16), at(0));
    assert_eq!(feeder.fill().unwrap().again, Again::Idle);
    assert_eq!(take(&mut reader, 4), vec![(0.0, 0.0); 4]);
    assert_eq!(reader.state(), State::Ended);
}

#[test]
fn loops_have_no_gap() {
    for length in [1, 2, 3, 15, 16, 17, 99, 100, 101, 500] {
        let start = Place {
            frame: 7,
            looped: Loop::new(10, 10 + length),
        };
        let (mut reader, mut feeder) = open(ramp(1000, 16), start);
        let expected = (7..10).chain((0..1200).map(|i| 10 + i % length));
        assert_eq!(
            play(&mut reader, &mut feeder, 1203),
            exact(expected),
            "{length}"
        );
        assert_eq!(reader.counters(), Counters::default());
    }
}

#[test]
fn loop_changes_are_joined_exactly() {
    let (mut reader, mut feeder) = open(ramp(1000, 16), at(0));
    play(&mut reader, &mut feeder, 10);
    reader.set_loop(Loop::new(200, 300)).unwrap();
    let expected = (10..300).chain(200..300).chain(200..210);
    assert_eq!(play(&mut reader, &mut feeder, 400), exact(expected));
    feeder.set_loop(None).unwrap();
    assert_eq!(play(&mut reader, &mut feeder, 790), exact(210..1000));
    assert_eq!(reader.state(), State::Ended);
}

#[test]
fn a_loop_that_ends_before_the_playhead_is_not_entered() {
    let (mut reader, mut feeder) = open(ramp(400, 16), at(100));
    play(&mut reader, &mut feeder, 10);
    reader.set_loop(Loop::new(20, 50)).unwrap();
    assert_eq!(play(&mut reader, &mut feeder, 290), exact(110..400));
}

#[test]
fn a_prepared_jump_is_exact() {
    let (mut reader, mut feeder) = open(ramp(1000, 16), at(0));
    play(&mut reader, &mut feeder, 10);
    reader.prepare(at(500)).unwrap();
    assert!(!reader.is_prepared(at(500)));
    fill_all(&mut feeder);
    assert!(reader.is_prepared(at(500)) && !reader.is_prepared(at(501)));
    assert_eq!(reader.seek(at(500)), Ok(Seek::Exact));
    assert_eq!(play(&mut reader, &mut feeder, 300), exact(500..800));
    assert_eq!(reader.counters(), Counters::default());
    assert!(!reader.is_prepared(at(500)), "using it uses it up");
}

#[test]
fn a_place_is_prepared_only_with_a_whole_fade_in_hand() {
    let (mut reader, mut feeder) = open(ramp(1000, 1), at(0));
    fill_all(&mut feeder);
    take(&mut reader, 1);
    fill_all(&mut feeder);
    feeder.prepare(at(500)).unwrap();
    for loaded in 0..F {
        assert!(!reader.is_prepared(at(500)), "{loaded} frames are too few");
        feeder.fill().unwrap();
    }
    assert!(reader.is_prepared(at(500)));
}

#[test]
fn an_unprepared_seek_fades_out_and_in_again() {
    let (mut reader, mut feeder) = open(ramp(1000, 16), at(0));
    play(&mut reader, &mut feeder, 10);
    assert_eq!(reader.seek(at(500)), Ok(Seek::Loading));
    assert_eq!(reader.position(), 500);
    let heard = take(&mut reader, 10);
    for (i, &(a, g)) in heard.iter().enumerate() {
        assert_eq!(g, gain(4usize.saturating_sub(i)));
        assert_eq!(a, (10 + i + 1) as f32 * g);
    }
    assert_eq!((reader.position(), reader.state()), (510, State::Loading));
    fill_all(&mut feeder);
    let heard = take(&mut reader, 10);
    for (i, &(a, g)) in heard.iter().enumerate() {
        assert_eq!(g, gain((i + 1).min(F)));
        assert_eq!(a, (510 + i + 1) as f32 * g);
    }
}

#[test]
fn a_seek_while_paused_has_no_tail() {
    let (mut reader, mut feeder) = open(ramp(1000, 16), at(0));
    play(&mut reader, &mut feeder, 10);
    reader.paused();
    reader.seek(at(500)).unwrap();
    assert_eq!(take(&mut reader, 4), vec![(0.0, 0.0); 4]);
}

#[test]
fn a_feeder_seek_starts_on_its_exact_frame() {
    let (mut reader, mut feeder) = open(ramp(1000, 16), at(0));
    play(&mut reader, &mut feeder, 10);
    for frame in [300, 400, 500] {
        feeder.seek(at(frame)).unwrap(); // only the last one counts
    }
    assert_eq!(
        take(&mut reader, 10),
        exact(10..20),
        "the old place plays on"
    );
    fill_all(&mut feeder);
    let heard = take(&mut reader, 15);
    assert_eq!(
        gains(&heard[..5]),
        [gain(4), gain(3), gain(2), gain(1), 0.0]
    );
    assert_eq!(heard[5..], exact(500..510));
}

#[test]
fn a_seek_and_a_loop_change_together() {
    let (to, other) = (
        Place {
            frame: 290,
            looped: Loop::new(280, 310),
        },
        Loop::new(250, 300),
    );
    let own = exact((290..310).chain(280..290));
    let changed = exact((290..300).chain(250..270));
    // The order of the two commands, and which half gives each.
    for case in 0..5 {
        let (mut reader, mut feeder) = open(ramp(1000, 16), at(0));
        play(&mut reader, &mut feeder, 10);
        let expected = match case {
            0 => {
                reader.seek(to).unwrap();
                reader.set_loop(other).unwrap();
                &changed
            }
            1 => {
                reader.set_loop(other).unwrap();
                reader.seek(to).unwrap();
                &own
            }
            2 => {
                feeder.seek(to).unwrap();
                feeder.set_loop(other).unwrap();
                &changed
            }
            3 => {
                feeder.seek(to).unwrap();
                fill_all(&mut feeder); // already on offer with the old loop
                reader.set_loop(other).unwrap();
                &changed
            }
            _ => {
                feeder.set_loop(other).unwrap();
                reader.seek(to).unwrap();
                &own
            }
        };
        fill_all(&mut feeder);
        if (2..4).contains(&case) {
            take(&mut reader, F); // the old place fades out
        }
        assert_eq!(&play(&mut reader, &mut feeder, 30), expected, "case {case}");
    }
}

#[test]
fn data_that_stops_without_warning_fades_to_zero() {
    for block in [1, 3, 7, 64] {
        for loaded in F..40 {
            let mut source = ramp(1000, 1);
            source.open = loaded as u64;
            let (mut reader, mut feeder) = open(source, at(0));
            fill_all(&mut feeder);
            assert_eq!(feeder.need().again, Again::NotYet);
            let mut heard = Vec::new();
            while heard.len() < 60 {
                heard.extend(take(&mut reader, block));
            }
            for (i, &(a, g)) in heard.iter().enumerate() {
                let hand = loaded.saturating_sub(i);
                let level = if hand > F { F } else { hand.saturating_sub(1) };
                assert_eq!(g, gain(level), "block {block}, loaded {loaded}, frame {i}");
                assert_eq!(a, (i + 1) as f32 * g);
            }
            assert_eq!(reader.state(), State::Late);
            assert_eq!(reader.counters().late_events, 1);
            assert_eq!(reader.counters().late_frames, (heard.len() - loaded) as u64);

            // Data returns: the sound is where it should be by now.
            let now = heard.len();
            feeder.source_mut().open = u64::MAX;
            fill_all(&mut feeder);
            for (i, (a, g)) in take(&mut reader, 10).into_iter().enumerate() {
                assert_eq!(g, gain((i + 1).min(F)));
                assert_eq!(a, (now + i + 1) as f32 * g);
            }
        }
    }
}

#[test]
fn an_error_fades_out_and_can_be_tried_again() {
    let mut source = ramp(1000, 1);
    source.bad = 50;
    let (mut reader, mut feeder) = open(source, at(0));
    let mut errors = 0;
    while feeder.need().again == Again::Now {
        errors += usize::from(feeder.fill().is_err());
        if reader.state() == State::Playing && reader.position() == 0 {
            take(&mut reader, 1);
        }
    }
    while reader.state() != State::Failed(Fault::Changed) {
        take(&mut reader, 1);
        errors += usize::from(feeder.fill().is_err());
        assert!(reader.position() <= 50);
    }
    assert_eq!((errors, reader.position()), (1, 50));
    take(&mut reader, 10);
    assert_eq!(reader.position(), 50, "the clock stands still");
    feeder.source_mut().bad = u64::MAX;
    feeder.retry();
    fill_all(&mut feeder);
    assert_eq!(take(&mut reader, 1), [(51.0 * gain(1), gain(1))]);
}

#[test]
fn a_dropped_feeder_is_a_fault_once_its_audio_is_used_up() {
    let (mut reader, mut feeder) = open(ramp(1000, 16), at(0));
    fill_all(&mut feeder);
    drop(feeder);
    assert_eq!(take(&mut reader, 50), exact(0..50));
    take(&mut reader, 100);
    assert_eq!(reader.state(), State::Failed(Fault::FeederGone));
}

#[test]
fn odd_buffers_and_bad_places_are_harmless() {
    let (mut reader, mut feeder) = open(ramp(1000, 16), at(0));
    fill_all(&mut feeder);
    assert_eq!(reader.read(&mut []).played, 0);
    let (mut a, mut b, mut c) = ([9.0f32; 4], [9.0f32; 2], [9.0f32; 4]);
    let block = reader.read(&mut [&mut a[..], &mut b[..], &mut c[..]]);
    assert_eq!(
        (block.played, a, b, c),
        (2, [1.0, 2.0, 0.0, 0.0], [1.0; 2], [0.0; 4])
    );
    assert_eq!(reader.seek(at(1001)), Err(OutOfRange));
    assert_eq!(feeder.set_loop(Loop::new(5, 1001)), Err(OutOfRange));
    assert_eq!(reader.position(), 2);
    for seconds in [0.0, 10.1, f64::NAN] {
        assert!(
            stream(
                ramp(9, 1),
                Config {
                    seconds,
                    start: at(0),
                    ..Config::default()
                }
            )
            .is_err()
        );
    }
}

#[test]
fn the_emptiest_stream_is_served_first() {
    let need = |urgency, again| Need {
        buffered: urgency,
        fullness: 0.0,
        urgency,
        again,
    };
    let soon = Again::After(Duration::from_millis(3));
    let needs = [
        need(0.5, Again::Now),
        need(0.1, Again::Now),
        need(0.0, soon),
    ];
    assert_eq!(next_up(needs), Next::Serve(1));
    assert_eq!(next_up([needs[2]]), Next::Wait(Duration::from_millis(3)));
    assert_eq!(next_up([]), Next::Wait(Duration::from_millis(10)));
}

/// The feeder reuses a slot only after the reader has played it: a reader that
/// stops while the feeder runs on, then reads in odd sizes up to the lane less
/// its fade reserve, hears every frame.
#[test]
fn a_slot_is_reused_only_after_it_was_played() {
    let (mut reader, mut feeder) = open(ramp(5000, 13), at(0));
    let mut next = 0u64;
    for size in [1, 7, 29, 40, 3, 31, 2, 37, 17, 11]
        .into_iter()
        .cycle()
        .take(400)
    {
        for _ in 0..50 {
            let _ = feeder.fill();
        }
        if next >= 5000 {
            break;
        }
        let n = size.min((5000 - next) as usize);
        let heard = take(&mut reader, n);
        if next == 0 && heard[0] == (0.0, 0.0) {
            continue; // still loading
        }
        assert_eq!(heard, exact(next..next + n as u64), "frames from {next}");
        next += n as u64;
    }
    assert!(next > 2000, "only {next} frames were checked");
}

/// A fade of any length and a straight curve: an unprepared seek fades out and back in through
/// exactly those levels.
#[test]
fn the_fade_length_and_curve_can_be_chosen() {
    const L: usize = 7;
    let config = Config {
        seconds: 0.1,
        start: at(0),
        fade: Fade {
            frames: Some(L as u32),
            curve: FadeCurve::Linear,
        },
        ..Config::default()
    };
    let (mut reader, mut feeder) = stream(ramp(1000, 16), config).unwrap();
    play(&mut reader, &mut feeder, 10);
    assert_eq!(reader.seek(at(500)), Ok(Seek::Loading));
    let heard = take(&mut reader, L + 2);
    for (i, &(a, g)) in heard.iter().enumerate() {
        let want = (L - 1).saturating_sub(i) as f32 / L as f32;
        assert_eq!(g, want, "fading out, frame {i}");
        assert_eq!(a, (10 + i + 1) as f32 * g);
    }
    fill_all(&mut feeder);
    let heard = take(&mut reader, L + 2);
    for (i, &(_, g)) in heard.iter().enumerate() {
        assert_eq!(g, (i + 1).min(L) as f32 / L as f32, "fading in, frame {i}");
    }
}

#[test]
fn a_fade_out_of_range_is_refused() {
    for frames in [0, 65_537] {
        let config = Config {
            fade: Fade {
                frames: Some(frames),
                curve: FadeCurve::Smooth,
            },
            ..Config::default()
        };
        assert!(stream(ramp(9, 1), config).is_err(), "{frames}");
    }
}

/// Memory the app provides: the stream plays from it, asks for the right size, refuses memory that
/// is too small, and drops it with the stream, not before.
#[test]
fn the_lanes_can_live_in_memory_the_app_provides() {
    use std::ptr::NonNull;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Mine {
        cells: Box<[SampleCell]>,
        drops: Arc<AtomicUsize>,
    }
    // SAFETY: the region is the boxed cells', which keep their address and
    // stay valid until `Mine` drops, and nothing else can reach them.
    unsafe impl RingMemory for Mine {
        fn region(&self) -> NonNull<f32> {
            self.cells.region()
        }
        fn len(&self) -> usize {
            RingMemory::len(&self.cells)
        }
    }
    impl Drop for Mine {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    let drops = Arc::new(AtomicUsize::new(0));
    let asked = Arc::new(AtomicUsize::new(0));
    let config = Config {
        seconds: 0.1,
        start: at(0),
        ..Config::default()
    };
    let (d, a) = (Arc::clone(&drops), Arc::clone(&asked));
    let (mut reader, mut feeder) = stream_in(ramp(1000, 16), config, move |n| {
        a.store(n, Ordering::SeqCst);
        Mine {
            cells: (0..n).map(|_| SampleCell::default()).collect(),
            drops: Arc::clone(&d),
        }
    })
    .unwrap();
    assert_eq!(
        asked.load(Ordering::SeqCst),
        2 * 100,
        "two channels of 0.1 s at 1 kHz"
    );
    assert_eq!(play(&mut reader, &mut feeder, 300), exact(0..300));
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    drop(reader);
    drop(feeder);
    collect();
    assert_eq!(
        drops.load(Ordering::SeqCst),
        2,
        "both lanes, with the stream"
    );

    let small = stream_in(ramp(1000, 16), config, |n| -> Box<[SampleCell]> {
        (0..n - 1).map(|_| SampleCell::default()).collect()
    });
    assert!(small.is_err(), "memory one sample short is refused");
}
