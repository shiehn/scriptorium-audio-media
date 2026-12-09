//! No file makes the decoder panic, and its three ways of decoding agree.
//!
//! The input is either a whole file, or damage applied to a small valid one, so that damage also lands deep inside
//! real chunks.
#![no_main]

use libfuzzer_sys::fuzz_target;
use scriptorium_codec::{DataDecoder, SliceSource, decode, decode_frames, parse_header};

fn chunk(out: &mut Vec<u8>, id: &[u8; 4], body: &[u8], big: bool) {
    let size = body.len() as u32;
    out.extend(id);
    out.extend(if big {
        size.to_be_bytes()
    } else {
        size.to_le_bytes()
    });
    out.extend(body);
    out.resize(out.len().next_multiple_of(2), 0);
}

/// A valid file with a few frames of sound.
fn valid(kind: u8, channels: u8, depth: u8) -> Vec<u8> {
    let channels = u16::from(channels % 8) + 1;
    let sound = |bytes: u16| vec![0x3c; usize::from(channels * bytes) * 5];
    let mut body = Vec::new();
    let (magic, name, big) = match kind % 4 {
        k @ (0 | 1) => {
            let (tag, bits) =
                [(1u16, 8u16), (1, 16), (1, 24), (1, 32), (3, 32), (3, 64)][usize::from(depth % 6)];
            let data = sound(bits / 8);
            if k == 1 {
                let mut sizes = u64::MAX.to_le_bytes().to_vec();
                sizes.extend((data.len() as u64).to_le_bytes());
                sizes.extend([0; 12]);
                chunk(&mut body, b"ds64", &sizes, false);
            }
            let mut fmt = Vec::new();
            for field in [tag, channels, 48_000, 0, 0, 0, channels * bits / 8, bits] {
                fmt.extend(field.to_le_bytes());
            }
            chunk(&mut body, b"fmt ", &fmt, false);
            chunk(&mut body, b"data", &data, false);
            (if k == 1 { b"RF64" } else { b"RIFF" }, b"WAVE", false)
        }
        k => {
            let types = [b"NONE", b"sowt", b"fl32", b"fl64"];
            let kind = usize::from(depth) % if k == 2 { 1 } else { 4 };
            let bits = [
                u16::from(depth / 4 % 32) + 1,
                u16::from(depth / 4 % 32) + 1,
                32,
                64,
            ][kind];
            let mut comm = channels.to_be_bytes().to_vec();
            comm.extend(5u32.to_be_bytes());
            comm.extend(bits.to_be_bytes());
            comm.extend([0x40, 0x0e, 0xbb, 0x80, 0, 0, 0, 0, 0, 0]);
            if k == 3 {
                comm.extend(types[kind]);
                comm.extend([0, 0]);
            }
            chunk(&mut body, b"COMM", &comm, true);
            let mut data = vec![0; 8];
            data.extend(sound(bits.div_ceil(8)));
            chunk(&mut body, b"SSND", &data, true);
            (b"FORM", if k == 2 { b"AIFF" } else { b"AIFC" }, true)
        }
    };
    let size = body.len() as u32 + 4;
    let mut file = magic.to_vec();
    file.extend(if big {
        size.to_be_bytes()
    } else {
        size.to_le_bytes()
    });
    file.extend(name);
    file.extend(body);
    file
}

fn same(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.to_bits() == b.to_bits())
}

fn check(file: &[u8], keep: usize, step: usize) -> bool {
    let Ok(sound) = decode(file, keep) else {
        return false;
    };
    // Never more samples than the file has bytes, and never a NaN.
    assert!(sound.samples.len() <= file.len());
    assert_eq!(sound.samples.len(), sound.frames * sound.channels);
    assert!(sound.samples.iter().all(|x| x.is_finite()));

    let header = parse_header(&mut SliceSource(file)).unwrap();
    let start = header.data_offset as usize;
    let data = &file[start..start + header.data_len as usize];

    let mut decoder = DataDecoder::new(&header, keep).unwrap();
    let mut pieces = vec![0.0; decoder.out_len()];
    for piece in data.chunks(step) {
        decoder.push(piece, &mut pieces).unwrap();
    }
    assert_eq!(decoder.finish().unwrap(), sound.stats);
    assert!(same(&pieces, &sound.samples));

    let from = step % (sound.frames + 1);
    let mut frames = vec![vec![0.0; sound.frames - from]; sound.channels];
    let mut outs: Vec<&mut [f32]> = frames.iter_mut().map(|c| &mut c[..]).collect();
    decode_frames(
        &header.format,
        &data[from * header.format.frame_bytes()..],
        &mut outs,
    );
    for (c, got) in frames.iter().enumerate() {
        assert!(same(got, &sound.channel(c)[from..]));
    }
    true
}

fuzz_target!(
    init: {
        for kind in 0..4 {
            for depth in 0..=255 {
                assert!(check(&valid(kind, depth, depth), 8, 7), "kind {kind}, depth {depth}");
            }
        }
    },
    |input: &[u8]| {
        let [mode, kind, channels, depth, at, keep, step, rest @ ..] = input else {
            let _ = decode(input, 2);
            return;
        };
        let (keep, step) = (usize::from(keep % 10), usize::from(*step) + 1);
        if mode % 3 == 0 {
            check(rest, keep, step);
            return;
        }
        let mut file = valid(*kind, *channels, *depth);
        let at = usize::from(*at) % file.len();
        for (i, byte) in rest.iter().enumerate() {
            match file.get_mut(at + i) {
                Some(b) => *b ^= byte,
                None => file.push(*byte),
            }
        }
        if mode % 3 == 2 {
            file.truncate(at + rest.len());
        }
        check(&file, keep, step);
    }
);
