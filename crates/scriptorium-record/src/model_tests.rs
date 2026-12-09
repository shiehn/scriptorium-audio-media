//! The buffer compared with a simple model: a list of everything the device
//! delivered, cut at the exact start and stop.
#![forbid(unsafe_code)]

use crate::report::Ended;
use crate::ring::{Piece, Pushed, Reader, RingConfig, ring, sum};

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// Reads one piece into `out`, interleaved. True at the end.
fn read(reader: &mut Reader, channels: usize, max: usize, out: &mut Vec<f32>) -> bool {
    let mut scratch = vec![vec![0.0; max]; channels];
    match reader.next(&mut scratch, max) {
        Piece::Nothing => false,
        Piece::Samples(n) => {
            for i in 0..n {
                out.extend(scratch.iter().map(|c| c[i]));
            }
            false
        }
        Piece::Lost(lost) => {
            out.resize(out.len() + sum(&lost) as usize * channels, 0.0);
            false
        }
        Piece::End(why) => {
            assert_eq!(why, Ended::Normal);
            true
        }
    }
}

fn one_take(seed: u64) {
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let channels = 1 + random.below(8);
    let (mut tap, mut reader) = ring(&RingConfig {
        channels,
        capacity: 16 + random.below(50),
        max_block: 16,
        gap_limit: u64::MAX,
        marks: 1 + random.below(4),
        mutant: None,
    });
    // Everything the device delivered, interleaved. Lost frames are zero.
    let mut device: Vec<f32> = Vec::new();
    let mut out = Vec::new();
    let first = random.below(40);
    tap.start_after(first as u64);
    let mut stop = usize::MAX;
    let mut next = 1.0;
    for turn in 0..80 {
        let now = device.len() / channels;
        if turn == 60 {
            let more = 1 + random.below(60);
            tap.stop_after(more as u64);
            stop = now + more;
        }
        let len = random.below(17);
        match random.below(8) {
            0 => {
                tap.lost(len as u64);
                device.resize((now + len) * channels, 0.0);
            }
            1 => {
                // One channel too many.
                let _ = tap.push(&vec![vec![1.0; len]; channels + 1]);
                device.resize((now + len) * channels, 0.0);
            }
            _ => {
                let mut block = vec![Vec::new(); channels];
                for _ in 0..len {
                    for channel in &mut block {
                        channel.push(next);
                        device.push(next);
                        next += 1.0;
                    }
                }
                if let Pushed::Overflowed { frames } = tap.push(&block) {
                    let end = (now + len).min(stop);
                    device[(end - frames) * channels..end * channels].fill(0.0);
                }
            }
        }
        for _ in 0..random.below(4) {
            let max = 1 + random.below(12);
            read(&mut reader, channels, max, &mut out);
        }
    }
    let stop = stop.min(device.len() / channels);
    tap.end(Ended::Normal);
    while !read(&mut reader, channels, 7, &mut out) {}
    assert_eq!(
        out,
        device[first.min(stop) * channels..stop * channels],
        "seed {seed}"
    );
}

#[test]
fn the_buffer_matches_a_simple_model() {
    let takes = if cfg!(miri) { 10 } else { 5_000 };
    for seed in 1..=takes {
        one_take(seed);
    }
}

#[test]
fn samples_keep_their_exact_bits() {
    let (mut tap, mut reader) = ring(&RingConfig {
        channels: 1,
        capacity: 8,
        max_block: 8,
        gap_limit: 8,
        marks: 1,
        mutant: None,
    });
    let bits = [0x7FC0_1234, 0x8000_0000, 1, 0x7F80_0000, 0x3F80_0001];
    assert_eq!(tap.push(&[bits.map(f32::from_bits)]), Pushed::Stored);
    let mut out = vec![vec![0.0; 8]];
    assert_eq!(reader.next(&mut out, 8), Piece::Samples(5));
    for (sample, bits) in out[0].iter().zip(bits) {
        assert_eq!(sample.to_bits(), bits);
    }
}
