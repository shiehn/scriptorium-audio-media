//! WAV, RF64 and BW64: the chunk walk, the `fmt ` rules, what is noted and what is refused, and the sample conversion.
//! Every file is built here, byte by byte. Every expected sample is an exact value, the same on every platform.

use scriptorium_codec::{
    Container, DataDecoder, DecodeError, Encoding, FIXED_TO_FLOAT, MAX_CHANNELS, MAX_CHUNKS,
    MAX_RATE, MIN_RATE, SliceSource, decode, decode_frames, parse_header,
};

/// A chunk: its id and body (the pad byte of an odd body is added by [`riff`] unless `pad` is false).
struct Chunk {
    id: [u8; 4],
    body: Vec<u8>,
    pad: bool,
}

fn chunk(id: &[u8; 4], body: Vec<u8>) -> Chunk {
    Chunk {
        id: *id,
        body,
        pad: true,
    }
}

/// A RIFF/WAVE file of `chunks`, its RIFF size `riff` (or the true one), with `magic` (`RIFF`, `RF64`, `BW64`).
fn riff_with(magic: &[u8; 4], riff: Option<u32>, chunks: &[Chunk]) -> Vec<u8> {
    let mut body = b"WAVE".to_vec();
    for c in chunks {
        body.extend(c.id);
        body.extend((c.body.len() as u32).to_le_bytes());
        body.extend(&c.body);
        if c.pad && c.body.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut f = magic.to_vec();
    f.extend(riff.unwrap_or(body.len() as u32).to_le_bytes());
    f.extend(body);
    f
}

fn riff(chunks: &[Chunk]) -> Vec<u8> {
    riff_with(b"RIFF", None, chunks)
}

/// A 16-byte `fmt ` body: tag, channels, rate, block align, bits (the byte rate is right, and unread).
fn fmt16(tag: u16, channels: u16, rate: u32, align: u16, bits: u16) -> Vec<u8> {
    let mut b = vec![];
    b.extend(tag.to_le_bytes());
    b.extend(channels.to_le_bytes());
    b.extend(rate.to_le_bytes());
    b.extend((rate * u32::from(align)).to_le_bytes());
    b.extend(align.to_le_bytes());
    b.extend(bits.to_le_bytes());
    b
}

/// The 16-byte sub-format GUID of `KSDATAFORMAT_SUBTYPE_PCM` (1) or `_IEEE_FLOAT` (3): the tag, then the fixed tail.
fn guid(sub: u16) -> Vec<u8> {
    let mut g = sub.to_le_bytes().to_vec();
    g.extend([
        0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
    ]);
    g
}

/// A 40-byte WAVE_FORMAT_EXTENSIBLE `fmt ` body.
fn fmt_ext(channels: u16, rate: u32, bits: u16, valid: u16, cb: u16, sub: Vec<u8>) -> Vec<u8> {
    let align = channels * (bits / 8);
    let mut b = fmt16(0xFFFE, channels, rate, align, bits);
    b.extend(cb.to_le_bytes());
    b.extend(valid.to_le_bytes());
    b.extend(0u32.to_le_bytes()); // channel mask
    b.extend(sub);
    b
}

fn pcm(channels: u16, bits: u16, data: Vec<u8>) -> Vec<u8> {
    let bytes = bits.div_ceil(8);
    riff(&[
        chunk(b"fmt ", fmt16(1, channels, 48_000, channels * bytes, bits)),
        chunk(b"data", data),
    ])
}

fn err(bytes: &[u8]) -> DecodeError {
    decode(bytes, 8).expect_err("refused")
}

/// 8-bit is unsigned: byte `b` is `(b − 128) / 128`, exactly, for all 256.
#[test]
fn pcm_8_bit_is_unsigned_offset_128() {
    let data: Vec<u8> = (0..=255).collect();
    let d = decode(&pcm(1, 8, data), 2).unwrap();
    assert_eq!(d.header.format.encoding, Encoding::U8);
    for b in 0..=255u8 {
        assert_eq!(
            d.samples[usize::from(b)],
            (f32::from(b) - 128.0) / 128.0,
            "{b}"
        );
    }
}

/// 16-bit: `v / 32768`, exactly, for all 65,536 values.
#[test]
fn pcm_16_bit_is_v_over_2_15() {
    let data: Vec<u8> = (i16::MIN..=i16::MAX).flat_map(i16::to_le_bytes).collect();
    let d = decode(&pcm(1, 16, data), 2).unwrap();
    for (k, v) in (i16::MIN..=i16::MAX).enumerate() {
        assert_eq!(
            d.samples[k].to_bits(),
            (f32::from(v) / 32_768.0).to_bits(),
            "{v}"
        );
    }
}

/// 24-bit (little-endian, sign-extended): `v / 2^23`, exactly, for all 2^24 values.
#[test]
fn pcm_24_bit_is_v_over_2_23() {
    let format = parse_header(&mut SliceSource(&pcm(1, 24, vec![0; 3])))
        .unwrap()
        .format;
    let mut out = vec![0f32; 1 << 16];
    for hi in 0..256u32 {
        let src: Vec<u8> = (0..1u32 << 16)
            .flat_map(|lo| {
                let u = hi << 16 | lo;
                [u as u8, (u >> 8) as u8, (u >> 16) as u8]
            })
            .collect();
        decode_frames(&format, &src, &mut [&mut out[..]]);
        for lo in 0..1u32 << 16 {
            let v = (((hi << 16 | lo) << 8) as i32) >> 8;
            assert_eq!(
                out[lo as usize].to_bits(),
                (v as f32 / 8_388_608.0).to_bits(),
                "{v}"
            );
        }
    }
}

/// 32-bit integers: the value rounded to `f32` (nearest, ties to even), times exactly 2^-31.
#[test]
fn pcm_32_bit_is_rounded_then_times_2_to_the_minus_31() {
    assert_eq!(FIXED_TO_FLOAT, 2f32.powi(-31));
    let vs = [
        i32::MIN,
        i32::MIN + 1,
        -1,
        0,
        1,
        255,
        256,
        257,
        0x0100_0001,
        0x0100_0002,
        0x0100_0003,
        0x7fff_ff7f,
        0x7fff_ff80,
        0x7fff_ffc0,
        i32::MAX,
    ];
    let data: Vec<u8> = vs.iter().flat_map(|v| v.to_le_bytes()).collect();
    let d = decode(&pcm(1, 32, data), 2).unwrap();
    for (k, &v) in vs.iter().enumerate() {
        assert_eq!(
            d.samples[k].to_bits(),
            (v as f32 * 2f32.powi(-31)).to_bits(),
            "{v}"
        );
    }
    assert_eq!(
        d.samples[vs.len() - 1],
        1.0,
        "i32::MAX rounds to 2^31: exactly 1"
    );
    assert_eq!(d.samples[0], -1.0);
    // 2^24 + 1 and 2^24 + 3 are ties between neighbours 2 apart: each rounds to the even one, 2^24 and 2^24 + 4.
    assert_eq!(
        d.samples[8],
        2f32.powi(24 - 31),
        "a tie rounds down to even"
    );
    assert_eq!(
        d.samples[10],
        (16_777_220.0f32) * 2f32.powi(-31),
        "a tie rounds up to even"
    );
}

/// Floats: 32-bit taken as is (bit for bit, subnormals and −0 included); 64-bit narrowed to `f32` (nearest). A NaN
/// or an infinity, or a 64-bit value beyond `f32`'s range, becomes 0 and is counted.
#[test]
fn floats_pass_and_non_finite_becomes_0() {
    let vs = [
        0.0f32,
        -0.0,
        1.0,
        -1.5,
        1e-40,
        -1e-45,
        f32::MAX,
        3.25e7,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];
    let data: Vec<u8> = vs.iter().flat_map(|v| v.to_le_bytes()).collect();
    let f = riff(&[
        chunk(b"fmt ", fmt16(3, 1, 48_000, 4, 32)),
        chunk(b"data", data),
    ]);
    let d = decode(&f, 2).unwrap();
    for (k, &v) in vs.iter().enumerate() {
        let want = if v.is_finite() { v } else { 0.0 };
        assert_eq!(d.samples[k].to_bits(), want.to_bits(), "{v}");
    }
    assert_eq!(d.stats.non_finite, 3);
    let ws = [
        0.1f64,
        -0.0,
        1.0 + f64::EPSILON,
        1e-46,
        1e39,
        -1e39,
        f64::NAN,
        0.333_333_333_333_333_3,
    ];
    let data: Vec<u8> = ws.iter().flat_map(|v| v.to_le_bytes()).collect();
    let f = riff(&[
        chunk(b"fmt ", fmt16(3, 1, 48_000, 8, 64)),
        chunk(b"data", data),
    ]);
    let d = decode(&f, 2).unwrap();
    for (k, &w) in ws.iter().enumerate() {
        let n = w as f32;
        let want = if n.is_finite() { n } else { 0.0 };
        assert_eq!(d.samples[k].to_bits(), want.to_bits(), "{w}");
    }
    assert_eq!(d.stats.non_finite, 3, "±1e39 overflow, and the NaN");
}

/// The encodings: tag 1 with 8, 16, 24 or 32 bits; tag 3 with 32 or 64. Every other tag and depth is refused.
#[test]
fn the_encodings() {
    for (tag, bits, ok) in [
        (1u16, 8u16, true),
        (1, 16, true),
        (1, 24, true),
        (1, 32, true),
        (3, 32, true),
        (3, 64, true),
        (1, 12, false),
        (1, 20, false),
        (1, 64, false),
        (3, 16, false),
        (3, 24, false),
        (2, 4, false),
        (6, 8, false),
        (0x55, 16, false),
    ] {
        let bytes = bits.div_ceil(8).max(1);
        let f = riff(&[
            chunk(b"fmt ", fmt16(tag, 1, 48_000, bytes, bits)),
            chunk(b"data", vec![0; 16]),
        ]);
        match decode(&f, 2) {
            Ok(_) => assert!(ok, "tag {tag}, {bits} bits accepted"),
            Err(e) => {
                assert!(!ok, "tag {tag}, {bits} bits refused: {e}");
                assert_eq!(
                    e,
                    DecodeError::UnsupportedEncoding {
                        tag: u32::from(tag),
                        bits
                    }
                );
            }
        }
    }
}

/// WAVE_FORMAT_EXTENSIBLE (tag 0xFFFE): the body must be at least 40 bytes, `cbSize` at least 22, the valid bits at
/// most the container's; the sub-format GUID must end in the fixed tail of the PCM / IEEE-float GUIDs, and its first
/// two bytes are the tag used. The valid bits are recorded, and don't change the samples.
#[test]
fn wave_format_extensible() {
    let data = 0x1234i16.to_le_bytes().to_vec();
    let ok = |b: Vec<u8>| decode(&riff(&[chunk(b"fmt ", b), chunk(b"data", data.clone())]), 2);
    let d = ok(fmt_ext(1, 48_000, 16, 12, 22, guid(1))).unwrap();
    assert_eq!(d.header.format.valid_bits, 12);
    assert_eq!(
        d.samples[0],
        f32::from(0x1234i16) / 32_768.0,
        "valid bits don't mask the sample"
    );
    assert_eq!(
        ok(fmt_ext(1, 48_000, 32, 32, 22, guid(3)))
            .unwrap()
            .header
            .format
            .encoding,
        Encoding::F32
    );
    let bad = |b: Vec<u8>| ok(b).expect_err("refused");
    assert!(
        matches!(
            bad(fmt_ext(1, 48_000, 16, 16, 22, guid(1))[..39].to_vec()),
            DecodeError::BadChunk { .. }
        ),
        "39 bytes"
    );
    assert!(
        matches!(
            bad(fmt_ext(1, 48_000, 16, 16, 21, guid(1))),
            DecodeError::BadChunk { .. }
        ),
        "cbSize 21"
    );
    assert!(
        matches!(
            bad(fmt_ext(1, 48_000, 16, 17, 22, guid(1))),
            DecodeError::BadChunk { .. }
        ),
        "valid above bits"
    );
    let mut g = guid(1);
    g[15] ^= 1;
    assert_eq!(
        bad(fmt_ext(1, 48_000, 16, 16, 22, g)),
        DecodeError::UnsupportedEncoding {
            tag: 0xFFFE,
            bits: 16
        }
    );
    assert_eq!(
        bad(fmt_ext(1, 48_000, 16, 16, 22, guid(2))),
        DecodeError::UnsupportedEncoding { tag: 2, bits: 16 }
    );
    assert!(
        ok(fmt_ext(1, 48_000, 16, 16, 30, guid(1))).is_ok(),
        "a larger cbSize is fine"
    );
}

/// The block alignment isn't trusted: any value is accepted, with a note when it isn't channels × bytes per sample,
/// and the frame size is always channels × bytes per sample.
#[test]
fn the_block_align_is_a_note() {
    let data: Vec<u8> = [1i16, 2, 3, 4]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    for align in [0u16, 1, 3, 4, 8, 0xFFFF] {
        let f = riff(&[
            chunk(b"fmt ", fmt16(1, 2, 48_000, align, 16)),
            chunk(b"data", data.clone()),
        ]);
        let d = decode(&f, 2).unwrap();
        assert_eq!(
            d.header.notes.block_align_mismatch,
            align != 4,
            "align {align}"
        );
        assert_eq!(d.frames, 2);
        assert_eq!(d.channel(0), [1.0 / 32_768.0, 3.0 / 32_768.0]);
        assert_eq!(d.channel(1), [2.0 / 32_768.0, 4.0 / 32_768.0]);
    }
}

/// The `fmt ` header's other limits: at least 16 bytes; 1 to 8 channels; a rate of 1 to 1,536,000 Hz.
#[test]
fn the_fmt_limits() {
    let f = |b: Vec<u8>| riff(&[chunk(b"fmt ", b), chunk(b"data", vec![0; 8])]);
    assert!(matches!(
        err(&f(fmt16(1, 1, 48_000, 2, 16)[..15].to_vec())),
        DecodeError::BadChunk { .. }
    ));
    assert_eq!(MAX_CHANNELS, 8);
    for ch in 1..=8u16 {
        assert!(
            decode(&f(fmt16(1, ch, 48_000, 2 * ch, 16)), 8).is_ok(),
            "{ch} channels"
        );
    }
    assert_eq!(
        err(&f(fmt16(1, 0, 48_000, 2, 16))),
        DecodeError::UnsupportedChannels(0)
    );
    assert_eq!(
        err(&f(fmt16(1, 9, 48_000, 18, 16))),
        DecodeError::UnsupportedChannels(9)
    );
    assert_eq!((MIN_RATE, MAX_RATE), (1.0, 1_536_000.0));
    for (rate, ok) in [
        (0u32, false),
        (1, true),
        (44_100, true),
        (1_536_000, true),
        (1_536_001, false),
    ] {
        assert_eq!(
            decode(&f(fmt16(1, 1, rate, 2, 16)), 2).is_ok(),
            ok,
            "{rate} Hz"
        );
    }
    assert_eq!(err(&f(fmt16(1, 1, 0, 2, 16))), DecodeError::BadSampleRate);
}

/// The chunk walk: chunks are found in any order; unknown ones are skipped; an odd-sized chunk is followed by its pad
/// byte (a writer that omits it misplaces every later chunk); the walk stops once both `fmt ` and `data` are found, so
/// a later duplicate isn't seen, but a duplicate before that is refused.
#[test]
fn the_chunk_walk() {
    let fmt = || chunk(b"fmt ", fmt16(1, 1, 48_000, 2, 16));
    let data = || chunk(b"data", 7i16.to_le_bytes().to_vec());
    let odd = || chunk(b"LIST", vec![1, 2, 3]);
    let d = decode(&riff(&[odd(), data(), odd(), fmt()]), 2).unwrap();
    assert_eq!(d.samples, [7.0 / 32_768.0], "any order, odd chunks padded");
    let unpadded = Chunk {
        pad: false,
        ..odd()
    };
    assert!(
        decode(&riff(&[unpadded, fmt(), data()]), 2).is_err(),
        "an unpadded odd chunk misplaces the rest"
    );
    assert!(
        decode(&riff(&[fmt(), data(), fmt(), data()]), 2).is_ok(),
        "after both, the walk stops"
    );
    assert_eq!(
        err(&riff(&[fmt(), fmt(), data()])),
        DecodeError::DuplicateChunk(*b"fmt ")
    );
    assert_eq!(
        err(&riff(&[data(), data(), fmt()])),
        DecodeError::DuplicateChunk(*b"data")
    );
    assert_eq!(err(&riff(&[data()])), DecodeError::MissingFormat);
    assert_eq!(err(&riff(&[fmt()])), DecodeError::MissingData);
    assert_eq!(err(b"RIFX\0\0\0\0WAVE"), DecodeError::NotAudio);
    assert_eq!(
        err(b"RIFF\0\0\0\0WAV"),
        DecodeError::NotAudio,
        "shorter than 12 bytes"
    );
    let walk = |junk: usize| {
        riff(
            &(0..junk)
                .map(|_| chunk(b"junk", vec![]))
                .chain([fmt(), data()])
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(MAX_CHUNKS, 4_096);
    assert!(
        decode(&walk(4_094), 2).is_ok(),
        "exactly 4096 chunks walked"
    );
    assert_eq!(
        err(&walk(4_095)),
        DecodeError::TooManyChunks,
        "a 4097th is refused"
    );
}

/// Sizes: the container ends at the RIFF size + 8 or the file's end, whichever is first (a mismatch is a note); a
/// `data` chunk claiming more than is present is clamped to what is, with a note; a trailing partial frame is ignored,
/// with a note; a `fmt ` body past the end is refused.
#[test]
fn sizes_are_clamped_with_notes() {
    let fmt = || chunk(b"fmt ", fmt16(1, 2, 48_000, 4, 16));
    let body: Vec<u8> = (0..10u8).collect();
    let mut f = riff(&[fmt(), chunk(b"data", body.clone())]);
    let at = f.len() - 10 - 4;
    f[at..at + 4].copy_from_slice(&1_000u32.to_le_bytes());
    let d = decode(&f, 2).unwrap();
    assert_eq!(d.header.notes.data_clamped, Some((1_000, 10)));
    assert!(
        d.header.notes.partial_frame,
        "10 bytes: 2 frames of 4 and 2 left over"
    );
    assert_eq!(d.frames, 2);
    let good = riff(&[fmt(), chunk(b"data", body[..8].to_vec())]);
    assert!(
        !decode(&good, 2)
            .unwrap()
            .header
            .notes
            .container_size_mismatch
    );
    let long = riff_with(
        b"RIFF",
        Some(10_000),
        &[fmt(), chunk(b"data", body[..8].to_vec())],
    );
    let d = decode(&long, 2).unwrap();
    assert!(d.header.notes.container_size_mismatch);
    assert_eq!(d.frames, 2);
    let short = riff_with(
        b"RIFF",
        Some(4 + 8 + 16),
        &[fmt(), chunk(b"data", body[..8].to_vec())],
    );
    assert_eq!(
        err(&short),
        DecodeError::MissingData,
        "a chunk past the RIFF size isn't walked"
    );
    let cut = &riff(&[fmt(), chunk(b"data", vec![])])[..30];
    assert!(
        matches!(err(cut), DecodeError::UnexpectedEof { .. }),
        "a fmt body past the end"
    );
}

/// RF64 and BW64: the first chunk must be `ds64` (at least 24 bytes: the RIFF size, then the data size, as 64-bit
/// values); a `data` size of 0xFFFFFFFF means the ds64 data size.
#[test]
fn rf64_and_bw64() {
    let samples: Vec<u8> = [5i16, -5].iter().flat_map(|v| v.to_le_bytes()).collect();
    let ds64 = |riff: u64, data: u64| {
        let mut b = riff.to_le_bytes().to_vec();
        b.extend(data.to_le_bytes());
        b.extend(0u64.to_le_bytes());
        chunk(b"ds64", b)
    };
    for magic in [b"RF64", b"BW64"] {
        let mut probe = riff_with(
            magic,
            Some(0xFFFF_FFFF),
            &[
                ds64(0, 4),
                chunk(b"fmt ", fmt16(1, 1, 48_000, 2, 16)),
                chunk(b"data", samples.clone()),
            ],
        );
        let total = probe.len() as u64 - 8;
        probe = riff_with(
            magic,
            Some(0xFFFF_FFFF),
            &[
                ds64(total, 4),
                chunk(b"fmt ", fmt16(1, 1, 48_000, 2, 16)),
                chunk(b"data", samples.clone()),
            ],
        );
        let at = probe.len() - 4 - 4;
        probe[at..at + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        let d = decode(&probe, 2).unwrap();
        assert_eq!(d.header.format.container, Container::Rf64);
        assert_eq!(
            d.samples,
            [5.0 / 32_768.0, -5.0 / 32_768.0],
            "data size from ds64"
        );
        assert!(!d.header.notes.container_size_mismatch);
        // The ds64 data size rules: here it says one sample though the chunk holds two.
        let mut one = probe.clone();
        let ds = 12 + 8 + 8;
        one[ds..ds + 8].copy_from_slice(&2u64.to_le_bytes());
        assert_eq!(
            decode(&one, 2).unwrap().samples,
            [5.0 / 32_768.0],
            "the ds64 size, not the chunk's bytes"
        );
        let no_ds64 = riff_with(
            magic,
            Some(0xFFFF_FFFF),
            &[
                chunk(b"fmt ", fmt16(1, 1, 48_000, 2, 16)),
                chunk(b"data", samples.clone()),
            ],
        );
        assert!(matches!(
            err(&no_ds64),
            DecodeError::BadChunk {
                id: [b'd', b's', b'6', b'4'],
                ..
            }
        ));
        // Another chunk first, long enough to pass for a ds64.
        let other_first = riff_with(
            magic,
            Some(0xFFFF_FFFF),
            &[
                chunk(b"JUNK", vec![0xFF; 28]),
                chunk(b"fmt ", fmt16(1, 1, 48_000, 2, 16)),
                chunk(b"data", samples.clone()),
            ],
        );
        assert!(matches!(
            err(&other_first),
            DecodeError::BadChunk { id, .. } if id == *b"ds64"
        ));
        let short = riff_with(
            magic,
            Some(0xFFFF_FFFF),
            &[
                chunk(b"ds64", vec![0; 23]),
                chunk(b"fmt ", fmt16(1, 1, 48_000, 2, 16)),
                chunk(b"data", samples.clone()),
            ],
        );
        assert!(matches!(err(&short), DecodeError::BadChunk { .. }));
    }
}

/// Channels: planar output (channel 0's frames first); at most `keep` channels, at least 1; the streamed decoder fed
/// any pieces gives the same samples, and a short stream is `Truncated`.
#[test]
fn channels_and_streaming() {
    let frames = 37usize;
    let data: Vec<u8> = (0..frames * 6)
        .flat_map(|k| ((k as i32 * 997 - 50_000) << 8 >> 8).to_le_bytes()[..3].to_vec())
        .collect();
    let f = riff(&[
        chunk(b"fmt ", fmt16(1, 6, 96_000, 18, 24)),
        chunk(b"data", data.clone()),
    ]);
    let d = decode(&f, 2).unwrap();
    assert_eq!((d.channels, d.frames), (2, frames));
    let v = |k: usize| ((k as i32 * 997 - 50_000) << 8 >> 8) as f32 / 8_388_608.0;
    for t in 0..frames {
        assert_eq!(d.channel(0)[t], v(t * 6));
        assert_eq!(d.channel(1)[t], v(t * 6 + 1));
    }
    assert_eq!(decode(&f, 0).unwrap().channels, 1);
    assert_eq!(decode(&f, 99).unwrap().channels, 6);
    let h = d.header;
    for piece in [1usize, 2, 5, 17, 64, 1_000] {
        let mut dec = DataDecoder::new(&h, 2).unwrap();
        let mut out = vec![0f32; dec.out_len()];
        for p in data.chunks(piece) {
            dec.push(p, &mut out).unwrap();
        }
        assert_eq!(out, d.samples, "pieces of {piece}");
        dec.finish().unwrap();
    }
    let mut dec = DataDecoder::new(&h, 2).unwrap();
    let mut out = vec![0f32; dec.out_len()];
    dec.push(&data[..data.len() - 1], &mut out).unwrap();
    assert!(matches!(dec.finish(), Err(DecodeError::Truncated { .. })));
}
