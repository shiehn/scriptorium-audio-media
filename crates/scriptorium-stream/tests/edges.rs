//! Edge cases: AIFF files, damaged headers, and positions near the top of `u64`.
#![cfg(all(not(target_family = "wasm"), feature = "fs"))]

use scriptorium_codec::{DecodeError, Source};
use scriptorium_stream::*;

#[derive(Clone)]
struct Mem(Vec<u8>);

impl Source for Mem {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DecodeError> {
        let from = usize::try_from(offset).ok().and_then(|o| self.0.get(o..));
        match from.and_then(|b| b.get(..buf.len())) {
            Some(bytes) => buf.copy_from_slice(bytes),
            None => return Err(DecodeError::UnexpectedEof { offset }),
        }
        Ok(())
    }
}

/// A sample rate as the 80-bit extended number of an AIFF `COMM` chunk.
fn extended(rate: u32) -> [u8; 10] {
    let shift = 31 - rate.leading_zeros();
    let exponent = (16383 + shift) as u16;
    let mantissa = u64::from(rate) << (63 - shift);
    let mut out = [0; 10];
    out[..2].copy_from_slice(&exponent.to_be_bytes());
    out[2..].copy_from_slice(&mantissa.to_be_bytes());
    out
}

/// The sample value of frame `f`, channel `c`, as a signed integer of `bits`.
fn value(f: usize, c: usize, bits: u32) -> i64 {
    let span = 1i64 << (bits - 1);
    ((f as i64 * 7919 + c as i64 * 104_729) % (2 * span)) - span
}

/// An AIFF file of `frames` frames of big-endian integers.
fn aiff(bits: u16, channels: u16, frames: usize) -> Vec<u8> {
    let bytes = usize::from(bits.div_ceil(8));
    let mut data: Vec<u8> = Vec::new();
    for f in 0..frames {
        for c in 0..usize::from(channels) {
            let v = value(f, c, u32::from(bits)) << (bytes * 8 - usize::from(bits));
            data.extend(&v.to_be_bytes()[8 - bytes..]);
        }
    }
    let mut comm = Vec::new();
    comm.extend(channels.to_be_bytes());
    comm.extend((frames as u32).to_be_bytes());
    comm.extend(bits.to_be_bytes());
    comm.extend(extended(8000));
    let mut body = b"AIFF".to_vec();
    body.extend(b"COMM");
    body.extend((comm.len() as u32).to_be_bytes());
    body.extend(comm);
    body.extend(b"SSND");
    body.extend((8 + data.len() as u32).to_be_bytes());
    body.extend([0; 8]);
    let odd = data.len() % 2 == 1;
    body.extend(data);
    if odd {
        body.push(0);
    }
    let mut out = b"FORM".to_vec();
    out.extend((body.len() as u32).to_be_bytes());
    out.extend(body);
    out
}

/// Plays to the end, or until `limit` blocks, and gives the first two channels.
/// Errors end the run; they are fine, panics are not.
fn play<S: Frames>(source: S, limit: usize) -> Option<[Vec<f32>; 2]> {
    let config = Config {
        seconds: 0.1,
        ..Config::default()
    };
    let (mut reader, mut feeder) = stream(source, config).ok()?;
    let mut heard = [Vec::new(), Vec::new()];
    for _ in 0..limit {
        if reader.state() == State::Ended {
            return Some(heard);
        }
        for _ in 0..64 {
            match feeder.fill() {
                Ok(n) if n.again == Again::Now => {}
                Ok(_) => break,
                Err(_) => return None,
            }
        }
        let (mut a, mut b) = ([0.0f32; 61], [0.0f32; 61]);
        let n = reader.read(&mut [&mut a[..], &mut b[..]]).played;
        heard[0].extend(&a[..n]);
        heard[1].extend(&b[..n]);
    }
    None
}

#[test]
fn aiff_files_stream_bit_exact() {
    for bits in [8, 12, 16, 20, 24, 32] {
        for channels in [1u16, 2, 3] {
            let frames = 2003;
            let file = aiff(bits, channels, frames);
            for read_bytes in [40, 999, DEFAULT_READ_BYTES] {
                let source = FileFrames::open(Mem(file.clone()), 2, read_bytes);
                let source = source.map_err(|(_, e)| e).unwrap();
                let heard = play(source, 10_000).expect("plays to the end");
                for (c, got) in heard.iter().enumerate() {
                    assert_eq!(got.len(), frames);
                    for (f, s) in got.iter().enumerate() {
                        let want = if c < usize::from(channels) {
                            value(f, c, u32::from(bits)) as f64 / (1u64 << (bits - 1)) as f64
                        } else {
                            0.0
                        };
                        assert_eq!(
                            s.to_bits(),
                            (want as f32).to_bits(),
                            "{bits} bits, {channels} channels, channel {c}, frame {f}"
                        );
                    }
                }
            }
        }
    }
}

/// A small fixed generator, so that every run tests the same files.
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[test]
fn damaged_headers_never_panic() {
    let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
    let originals = [aiff(16, 2, 300), aiff(24, 1, 301), {
        let side = vec![0.25f32; 300];
        scriptorium_codec::encode_wav(
            &[&side[..], &side[..]],
            8000,
            scriptorium_codec::SampleFormat::I24,
        )
        .unwrap()
    }];
    let (mut opened, mut played) = (0, 0);
    for round in 0..3000 {
        let mut file = originals[round % originals.len()].clone();
        match noise.below(4) {
            0 => file.truncate(noise.below(file.len())),
            1 => {
                for _ in 0..1 + noise.below(4) {
                    let at = noise.below(64.min(file.len()));
                    file[at] = noise.next() as u8;
                }
            }
            2 => {
                // A size or count field set to an extreme value.
                let at = noise.below(60.min(file.len() - 4));
                let v = [0, 1, u32::MAX, u32::MAX - 1, 1 << 31][noise.below(5)];
                file[at..at + 4].copy_from_slice(&v.to_be_bytes());
            }
            _ => {
                let at = noise.below(file.len());
                file.splice(at..at, (0..noise.below(20)).map(|_| noise.next() as u8));
            }
        }
        if let Ok(source) = FileFrames::open(Mem(file), 2, 1 + noise.below(5000)) {
            opened += 1;
            played += usize::from(play(source, 400).is_some());
        }
    }
    println!("3000 damaged files: {opened} opened, {played} played to the end");
    assert!(
        opened > 100 && played > 50,
        "the damage was too heavy to test anything"
    );
}

/// Frame `f` holds `f % 997` on the left and `f % 991` on the right.
struct Far {
    frames: u64,
}

impl Frames for Far {
    fn info(&self) -> Info {
        Info {
            channels: 2,
            sample_rate: 1000.0,
            frames: self.frames,
        }
    }
    fn preferred(&self) -> usize {
        37
    }
    fn read(&mut self, frame: u64, outs: &mut [&mut [f32]]) -> Result<(), StreamError> {
        let [l, r] = outs else {
            unreachable!("two channels")
        };
        for (i, (l, r)) in l.iter_mut().zip(r.iter_mut()).enumerate() {
            let f = frame + i as u64;
            *l = (f % 997) as f32;
            *r = (f % 991) as f32;
        }
        Ok(())
    }
}

fn far(frames: u64, start: Place) -> Option<[Vec<f32>; 2]> {
    let config = Config {
        seconds: 0.1,
        start,
        ..Config::default()
    };
    let (mut reader, mut feeder) = stream(Far { frames }, config).ok()?;
    while feeder.need().again == Again::Now {
        feeder.fill().unwrap();
    }
    let mut heard = [Vec::new(), Vec::new()];
    for _ in 0..40 {
        while feeder.need().again == Again::Now {
            feeder.fill().unwrap();
        }
        let (mut a, mut b) = ([0.0f32; 23], [0.0f32; 23]);
        let n = reader.read(&mut [&mut a[..], &mut b[..]]).played;
        heard[0].extend(&a[..n]);
        heard[1].extend(&b[..n]);
    }
    Some(heard)
}

fn expected(frames: impl Iterator<Item = u64>) -> [Vec<f32>; 2] {
    let frames: Vec<u64> = frames.collect();
    [
        frames.iter().map(|f| (f % 997) as f32).collect(),
        frames.iter().map(|f| (f % 991) as f32).collect(),
    ]
}

#[test]
fn the_end_of_a_huge_file_is_exact() {
    for frames in [1u64 << 62, (1 << 63) - 1, 1 << 63, u64::MAX - 1, u64::MAX] {
        let start = frames - 100;
        let Some(heard) = far(
            frames,
            Place {
                frame: start,
                looped: None,
            },
        ) else {
            continue; // refusing such a file is fine
        };
        let n = heard[0].len();
        assert!(n >= 100, "{frames}: only {n} frames");
        let mut want = expected(start..frames);
        want[0].resize(n, 0.0);
        want[1].resize(n, 0.0);
        assert_eq!(heard, want, "{frames} frames");
    }
}

#[test]
fn a_loop_at_the_top_of_u64_is_exact() {
    for frames in [1u64 << 63, u64::MAX] {
        let (a, b) = (frames - 50, frames - 3);
        let Some(looped) = Loop::new(a, b) else {
            continue;
        };
        let Some(heard) = far(
            frames,
            Place {
                frame: a - 10,
                looped: Some(looped),
            },
        ) else {
            continue;
        };
        let n = heard[0].len();
        assert!(n > 200, "{frames}: only {n} frames");
        let plan = (a - 10..b).chain(std::iter::repeat_with(|| a..b).flatten());
        assert_eq!(heard, expected(plan.take(n)), "{frames} frames");
    }
}
