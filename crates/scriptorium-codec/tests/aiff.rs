//! AIFF and AIFF-C: the chunk walk, the `COMM` and `SSND` rules, what is noted and what is refused, and the sample
//! conversion. Every file is built here, byte by byte. Every expected sample is an exact value, the same on every platform.

use scriptorium_codec::{
    Container, DecodeError, Encoding, Endian, SliceSource, decode, decode_frames, extended_to_f64,
    parse_header,
};

/// A chunk: its id and body (the pad byte of an odd body is added by [`form`] unless `pad` is false).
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

/// A FORM file of type `kind` (`AIFF`, `AIFC`) with `chunks`, its FORM size `size` (or the true one).
fn form_with(kind: &[u8; 4], size: Option<u32>, chunks: &[Chunk]) -> Vec<u8> {
    let mut body = kind.to_vec();
    for c in chunks {
        body.extend(c.id);
        body.extend((c.body.len() as u32).to_be_bytes());
        body.extend(&c.body);
        if c.pad && c.body.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut f = b"FORM".to_vec();
    f.extend(size.unwrap_or(body.len() as u32).to_be_bytes());
    f.extend(body);
    f
}

/// The 80-bit extended form of a positive normal `f64`, exactly (sign 0, the 15-bit exponent, the 64-bit mantissa
/// with its explicit integer bit).
fn ext(x: f64) -> [u8; 10] {
    assert!(x.is_normal() && x > 0.0);
    let bits = x.to_bits();
    let e = ((bits >> 52) & 0x7ff) as i32 - 1023;
    let mant = (1u64 << 63) | ((bits & ((1u64 << 52) - 1)) << 11);
    raw_ext((e + 16_383) as u16, mant)
}

fn raw_ext(se: u16, mant: u64) -> [u8; 10] {
    let mut b = [0u8; 10];
    b[..2].copy_from_slice(&se.to_be_bytes());
    b[2..].copy_from_slice(&mant.to_be_bytes());
    b
}

/// A `COMM` body: channels, frames, sample size, the rate's 10 bytes; for AIFF-C, the compression type and a name.
fn comm(
    channels: u16,
    frames: u32,
    bits: u16,
    rate: [u8; 10],
    compression: Option<&[u8; 4]>,
) -> Vec<u8> {
    let mut b = channels.to_be_bytes().to_vec();
    b.extend(frames.to_be_bytes());
    b.extend(bits.to_be_bytes());
    b.extend(rate);
    if let Some(c) = compression {
        b.extend(c);
        b.extend([4, b'n', b'a', b'm', b'e', 0]); // a pascal string, even-padded
    }
    b
}

/// An `SSND` body: the offset, the block size, `offset` bytes of junk, then the data.
fn ssnd(offset: u32, block: u32, data: &[u8]) -> Vec<u8> {
    let mut b = offset.to_be_bytes().to_vec();
    b.extend(block.to_be_bytes());
    b.extend(std::iter::repeat_n(0xEE, offset as usize));
    b.extend(data);
    b
}

/// An AIFF (compression `None`) or AIFF-C file of `channels` × `bits` at 48 kHz holding `data`.
fn file(compression: Option<&[u8; 4]>, channels: u16, bits: u16, data: &[u8]) -> Vec<u8> {
    let bytes = usize::from(bits.div_ceil(8).max(if bits == 0 { 4 } else { 1 }));
    let frames = (data.len() / (bytes * usize::from(channels.clamp(1, 8)))) as u32;
    let kind = if compression.is_some() {
        b"AIFC"
    } else {
        b"AIFF"
    };
    form_with(
        kind,
        None,
        &[
            chunk(
                b"COMM",
                comm(channels, frames, bits, ext(48_000.0), compression),
            ),
            chunk(b"SSND", ssnd(0, 0, data)),
        ],
    )
}

fn err(bytes: &[u8]) -> DecodeError {
    decode(bytes, 8).expect_err("refused")
}

/// 8-bit AIFF samples are signed: byte `b` is `(b as i8) / 128`, exactly, for all 256 (AIFF, `twos` and `sowt`).
#[test]
fn pcm_8_bit_is_signed() {
    let data: Vec<u8> = (0..=255).collect();
    for c in [None, Some(b"twos"), Some(b"sowt"), Some(b"NONE")] {
        let d = decode(&file(c, 1, 8, &data), 2).unwrap();
        assert_eq!(d.header.format.encoding, Encoding::I8);
        for b in 0..=255u8 {
            assert_eq!(
                d.samples[usize::from(b)],
                f32::from(b as i8) / 128.0,
                "{c:?} {b}"
            );
        }
    }
}

/// 16-bit: `v / 2^15` exactly, for all 65,536 values, big-endian (AIFF, `NONE`, `twos`) and little-endian (`sowt`).
#[test]
fn pcm_16_bit_both_endians() {
    for (c, big) in [
        (None, true),
        (Some(b"NONE"), true),
        (Some(b"twos"), true),
        (Some(b"sowt"), false),
    ] {
        let data: Vec<u8> = (i16::MIN..=i16::MAX)
            .flat_map(|v| {
                if big {
                    v.to_be_bytes()
                } else {
                    v.to_le_bytes()
                }
            })
            .collect();
        let d = decode(&file(c, 1, 16, &data), 2).unwrap();
        assert_eq!(
            d.header.format.endian,
            if big { Endian::Big } else { Endian::Little }
        );
        for (k, v) in (i16::MIN..=i16::MAX).enumerate() {
            assert_eq!(
                d.samples[k].to_bits(),
                (f32::from(v) / 32_768.0).to_bits(),
                "{c:?} {v}"
            );
        }
    }
}

/// 24-bit: `v / 2^23` exactly, for all 2^24 values, big-endian and `sowt`.
#[test]
fn pcm_24_bit_both_endians() {
    for (c, big) in [(None, true), (Some(b"sowt"), false)] {
        let format = parse_header(&mut SliceSource(&file(c, 1, 24, &[0; 3])))
            .unwrap()
            .format;
        let mut out = vec![0f32; 1 << 16];
        for hi in 0..256u32 {
            let src: Vec<u8> = (0..1u32 << 16)
                .flat_map(|lo| {
                    let u = hi << 16 | lo;
                    let (a, b, c) = ((u >> 16) as u8, (u >> 8) as u8, u as u8);
                    if big { [a, b, c] } else { [c, b, a] }
                })
                .collect();
            decode_frames(&format, &src, &mut [&mut out[..]]);
            for lo in 0..1u32 << 16 {
                let v = (((hi << 16 | lo) << 8) as i32) >> 8;
                assert_eq!(
                    out[lo as usize].to_bits(),
                    (v as f32 / 8_388_608.0).to_bits(),
                    "{c:?} {v}"
                );
            }
        }
    }
}

/// 32-bit integers: `round_to_f32(v) × 2^-31` (nearest, ties to even), both endians.
#[test]
fn pcm_32_bit_both_endians() {
    let vs = [
        i32::MIN,
        -1,
        0,
        1,
        0x0100_0001,
        0x0100_0003,
        0x7fff_ff80,
        i32::MAX,
    ];
    for (c, big) in [(None, true), (Some(b"sowt"), false)] {
        let data: Vec<u8> = vs
            .iter()
            .flat_map(|v| {
                if big {
                    v.to_be_bytes()
                } else {
                    v.to_le_bytes()
                }
            })
            .collect();
        let d = decode(&file(c, 1, 32, &data), 2).unwrap();
        for (k, &v) in vs.iter().enumerate() {
            assert_eq!(
                d.samples[k].to_bits(),
                (v as f32 * 2f32.powi(-31)).to_bits(),
                "{c:?} {v}"
            );
        }
        assert_eq!(d.samples[7], 1.0);
    }
}

/// The sample size sets the container: 1-8 bits in one byte, 9-16 in two, 17-24 in three, 25-32 in four. A sample
/// narrower than its container is read as the whole container (it's left-justified in it): nothing is masked.
/// 0 bits and more than 32 are refused for integers, as an unsupported encoding.
#[test]
fn the_sample_size_sets_the_container() {
    for (bits, enc) in [
        (1u16, Encoding::I8),
        (8, Encoding::I8),
        (9, Encoding::I16),
        (12, Encoding::I16),
        (16, Encoding::I16),
        (17, Encoding::I24),
        (24, Encoding::I24),
        (25, Encoding::I32),
        (32, Encoding::I32),
    ] {
        let bytes = usize::from(bits.div_ceil(8));
        let d = decode(&file(None, 1, bits, &vec![0x7f; bytes]), 2).unwrap();
        assert_eq!(d.header.format.encoding, enc, "{bits} bits");
        assert_eq!(d.header.format.valid_bits, bits);
    }
    let d = decode(&file(None, 1, 12, &[0x12, 0x3f]), 2).unwrap();
    assert_eq!(
        d.samples,
        [f32::from(0x123fi16) / 32_768.0],
        "the low 4 bits aren't masked"
    );
    assert_eq!(
        err(&file(None, 1, 0, &[0; 4])),
        DecodeError::UnsupportedEncoding {
            tag: u32::from_be_bytes(*b"NONE"),
            bits: 0
        },
        "0 bits"
    );
    assert_eq!(
        err(&file(None, 1, 33, &[0; 8])),
        DecodeError::UnsupportedEncoding {
            tag: u32::from_be_bytes(*b"NONE"),
            bits: 33
        }
    );
}

/// Floats (`fl32`/`FL32`, `fl64`/`FL64`): big-endian; the sample size isn't read (0 is fine); `f32` bit for bit,
/// `f64` narrowed; a NaN or an infinity becomes 0, counted.
#[test]
fn floats() {
    let vs = [0.0f32, -0.0, 1.5, 1e-40, f32::MAX, f32::NAN, f32::INFINITY];
    let data: Vec<u8> = vs.iter().flat_map(|v| v.to_be_bytes()).collect();
    for c in [b"fl32", b"FL32"] {
        for bits in [0u16, 32, 7] {
            let d = decode(&file(Some(c), 1, bits, &data), 2).unwrap();
            assert_eq!(
                (d.header.format.encoding, d.header.format.endian),
                (Encoding::F32, Endian::Big)
            );
            for (k, &v) in vs.iter().enumerate() {
                assert_eq!(
                    d.samples[k].to_bits(),
                    if v.is_finite() { v } else { 0.0 }.to_bits(),
                    "{v}"
                );
            }
            assert_eq!(d.stats.non_finite, 2);
        }
    }
    let ws = [0.1f64, -2.5, 1e39, f64::NAN, 1e-46];
    let data: Vec<u8> = ws.iter().flat_map(|v| v.to_be_bytes()).collect();
    for c in [b"fl64", b"FL64"] {
        let d = decode(&file(Some(c), 1, 64, &data), 2).unwrap();
        for (k, &w) in ws.iter().enumerate() {
            let n = w as f32;
            assert_eq!(
                d.samples[k].to_bits(),
                if n.is_finite() { n } else { 0.0 }.to_bits(),
                "{w}"
            );
        }
        assert_eq!(d.stats.non_finite, 2);
    }
}

/// The compression types: `NONE`, `twos`, `sowt`, `fl32`, `FL32`, `fl64`, `FL64`. Every other is refused, its four
/// bytes as a big-endian tag. AIFF (not AIFF-C) has no compression field: `NONE`.
#[test]
fn the_compression_types() {
    for c in [
        b"ulaw", b"alaw", b"ima4", b"MAC3", b"raw ", b"in24", b"none", b"SOWT", b"Fl32",
    ] {
        assert_eq!(
            err(&file(Some(c), 1, 16, &[0; 4])),
            DecodeError::UnsupportedEncoding {
                tag: u32::from_be_bytes(*c),
                bits: 16
            },
            "{c:?}"
        );
    }
    let d = decode(&file(None, 1, 16, &[0; 4]), 2).unwrap();
    assert_eq!(d.header.format.container, Container::Aiff);
    assert_eq!(
        decode(&file(Some(b"NONE"), 1, 16, &[0; 4]), 2)
            .unwrap()
            .header
            .format
            .container,
        Container::Aifc
    );
}

/// The `COMM` size: AIFF needs at least 18 bytes, AIFF-C 22; a `COMM` body past the end is refused.
#[test]
fn the_comm_size() {
    let ssnd0 = || chunk(b"SSND", ssnd(0, 0, &[0; 2]));
    let c = comm(1, 1, 16, ext(48_000.0), None);
    assert!(
        decode(
            &form_with(b"AIFF", None, &[chunk(b"COMM", c.clone()), ssnd0()]),
            2
        )
        .is_ok()
    );
    assert!(matches!(
        err(&form_with(
            b"AIFF",
            None,
            &[chunk(b"COMM", c[..17].to_vec()), ssnd0()]
        )),
        DecodeError::BadChunk { .. }
    ));
    assert!(
        matches!(
            err(&form_with(
                b"AIFC",
                None,
                &[chunk(b"COMM", c.clone()), ssnd0()]
            )),
            DecodeError::BadChunk { .. }
        ),
        "AIFF-C needs 22"
    );
    let mut x = comm(1, 1, 16, ext(48_000.0), Some(b"NONE"));
    x.truncate(22);
    assert!(
        decode(&form_with(b"AIFC", None, &[chunk(b"COMM", x), ssnd0()]), 2).is_ok(),
        "22 bytes, no name"
    );
    let f = form_with(b"AIFF", None, &[chunk(b"COMM", c)]);
    assert!(matches!(err(&f[..30]), DecodeError::UnexpectedEof { .. }));
}

/// The rate: the 80-bit extended value, `mantissa × 2^(exponent − 16383 − 63)`, rounded once to `f64` (nearest, ties
/// to even); the integer bit isn't assumed (an unnormalized mantissa counts as is). It must then be finite and in
/// [1, 1,536,000] Hz; non-integer rates are kept.
#[test]
fn the_extended_rate() {
    for r in [
        1.0,
        8_000.0,
        11_025.0,
        44_100.0,
        48_000.0,
        96_000.0,
        192_000.0,
        1_536_000.0,
        44_100.5,
        22_050.25,
        7_999.999_999_999_999,
        1.0 / 3.0 * 30_000.0,
    ] {
        assert_eq!(extended_to_f64(&ext(r)), r, "{r}");
        let f = form_with(
            b"AIFF",
            None,
            &[
                chunk(b"COMM", comm(1, 1, 16, ext(r), None)),
                chunk(b"SSND", ssnd(0, 0, &[0; 2])),
            ],
        );
        assert_eq!(decode(&f, 2).unwrap().header.format.sample_rate, r, "{r}");
    }
    // Rounding the 64-bit mantissa to 53 bits: a half-way low part rounds to even.
    let e = 16_383 + 15; // 2^15 .. 2^16
    let base = 0xBB80_0000_0000_0000u64; // 48,000 × 2^48
    assert_eq!(
        extended_to_f64(&raw_ext(e, base | 0x400)),
        48_000.0,
        "a tie, to even (down)"
    );
    // At 48,000 an f64's unit in the last place is 2^-37: 0x400 is half of it, 0xC00 one and a half.
    assert_eq!(
        extended_to_f64(&raw_ext(e, base | 0xC00)),
        48_000.0 + 2f64.powi(-36),
        "a tie, to even (up)"
    );
    assert_eq!(
        extended_to_f64(&raw_ext(e, base | 0x401)),
        48_000.0 + 2f64.powi(-37),
        "above the tie"
    );
    // Unnormalized: the mantissa as is.
    assert_eq!(
        extended_to_f64(&raw_ext(16_383 + 16, 0x5DC0_0000_0000_0000)),
        48_000.0
    );
    // The refusals: NaN or infinity (exponent 0x7FFF), zero, negative, below 1 Hz, above 1,536,000, far out of range.
    let refused = |x: [u8; 10]| {
        let f = form_with(
            b"AIFF",
            None,
            &[
                chunk(b"COMM", comm(1, 1, 16, x, None)),
                chunk(b"SSND", ssnd(0, 0, &[0; 2])),
            ],
        );
        err(&f)
    };
    for x in [
        raw_ext(0x7FFF, 0),
        raw_ext(0x7FFF, 1 << 63 | 1),
        raw_ext(16_398, 0),
        raw_ext(0x8000 | (16_383 + 15), base),
        ext(0.5),
        ext(1_536_000.000_000_2),
        raw_ext(1, 1 << 63),
        raw_ext(0x7FFE, 1 << 63),
        raw_ext(0, 1),
    ] {
        assert_eq!(refused(x), DecodeError::BadSampleRate, "{x:02x?}");
    }
    assert!(extended_to_f64(&raw_ext(0x7FFF, 0)).is_nan());
    assert_eq!(
        extended_to_f64(&raw_ext(0x8000 | (16_383 + 15), base)),
        -48_000.0
    );
}

/// Channels: 1 to 8; 0, 9 and any count with the top bit set are refused.
#[test]
fn the_channels() {
    for ch in 1..=8u16 {
        let data = vec![0u8; 2 * usize::from(ch)];
        assert!(decode(&file(None, ch, 16, &data), 8).is_ok(), "{ch}");
    }
    for ch in [0u16, 9, 0x8000, 0xFFFF] {
        assert_eq!(
            err(&file(None, ch, 16, &[0; 4])),
            DecodeError::UnsupportedChannels(ch),
            "{ch}"
        );
    }
}

/// `SSND`: the sound data starts `offset` bytes after the chunk's 8-byte header fields; the block size is read and
/// ignored. Its size must be at least 8, those 8 bytes must lie within the container, and the offset must be at most
/// the chunk's size − 8. The data runs to the chunk's
/// end, clamped to the file, with a note.
#[test]
fn the_ssnd_offset_and_block_size() {
    let data: Vec<u8> = [100i16, -200, 300]
        .iter()
        .flat_map(|v| v.to_be_bytes())
        .collect();
    let want: Vec<f32> = [100.0f32, -200.0, 300.0]
        .iter()
        .map(|v| v / 32_768.0)
        .collect();
    for (offset, block) in [(0u32, 0u32), (1, 0), (7, 4096), (64, 1), (0, 0xFFFF_FFFF)] {
        let f = form_with(
            b"AIFF",
            None,
            &[
                chunk(b"COMM", comm(1, 3, 16, ext(48_000.0), None)),
                chunk(b"SSND", ssnd(offset, block, &data)),
            ],
        );
        assert_eq!(
            decode(&f, 2).unwrap().samples,
            want,
            "offset {offset}, block {block}"
        );
    }
    let c = || chunk(b"COMM", comm(1, 3, 16, ext(48_000.0), None));
    assert!(
        matches!(
            err(&form_with(
                b"AIFF",
                None,
                &[c(), chunk(b"SSND", vec![0; 7])]
            )),
            DecodeError::BadChunk { .. }
        ),
        "shorter than 8"
    );
    let mut past = ssnd(0, 0, &data);
    past[..4].copy_from_slice(&7u32.to_be_bytes());
    assert!(
        matches!(
            err(&form_with(b"AIFF", None, &[c(), chunk(b"SSND", past)])),
            DecodeError::BadChunk { .. }
        ),
        "offset past the chunk"
    );
    let mut at_end = ssnd(0, 0, &data);
    at_end[..4].copy_from_slice(&6u32.to_be_bytes());
    let d = decode(&form_with(b"AIFF", None, &[c(), chunk(b"SSND", at_end)]), 2).unwrap();
    assert_eq!(d.frames, 0, "an offset of the whole data leaves none");
    // The 8-byte offset and block size past the container's end: the file cut inside them, or the FORM size ending
    // inside them while the file goes on.
    let whole = form_with(b"AIFF", None, &[c(), chunk(b"SSND", ssnd(0, 0, &data))]);
    let header_at = whole.len() - data.len() - 8;
    assert!(
        matches!(
            err(&whole[..header_at + 4]),
            DecodeError::UnexpectedEof { .. }
        ),
        "the file ends inside them"
    );
    let mut bounded = whole.clone();
    bounded[4..8].copy_from_slice(&((header_at + 4 - 8) as u32).to_be_bytes());
    assert!(
        matches!(err(&bounded), DecodeError::UnexpectedEof { .. }),
        "the FORM ends inside them"
    );
    let mut f = form_with(b"AIFF", None, &[c(), chunk(b"SSND", ssnd(0, 0, &data))]);
    f.truncate(f.len() - 2);
    let d = decode(&f, 2).unwrap();
    assert_eq!(
        d.header.notes.data_clamped,
        Some((6, 4)),
        "the frames' bytes declared and present"
    );
    assert_eq!(d.samples, want[..2]);
}

/// `numSampleFrames` rules the frame count: fewer frames than the data holds plays only those (no partial-frame
/// note); more is clamped to the data, with a note. With no `SSND`, a count of 0 is a file of no frames, and any other
/// count is `MissingData`.
#[test]
fn the_frame_count() {
    let data: Vec<u8> = (1..=5i16).flat_map(|v| v.to_be_bytes()).collect();
    let f = |n: u32, d: &[u8]| {
        form_with(
            b"AIFF",
            None,
            &[
                chunk(b"COMM", comm(1, n, 16, ext(48_000.0), None)),
                chunk(b"SSND", ssnd(0, 0, d)),
            ],
        )
    };
    let d = decode(&f(3, &data), 2).unwrap();
    assert_eq!(d.frames, 3);
    assert_eq!(d.header.notes, Default::default());
    let d = decode(&f(9, &data), 2).unwrap();
    assert_eq!(d.frames, 5);
    assert_eq!(d.header.notes.data_clamped, Some((18, 10)));
    let d = decode(&f(3, &data[..9]), 2).unwrap();
    assert!(
        !d.header.notes.partial_frame,
        "the count, not the bytes, ends the data"
    );
    let none = |n: u32| {
        form_with(
            b"AIFF",
            None,
            &[chunk(b"COMM", comm(1, n, 16, ext(48_000.0), None))],
        )
    };
    assert_eq!(decode(&none(0), 2).unwrap().frames, 0);
    assert_eq!(err(&none(1)), DecodeError::MissingData);
}

/// The FORM walk: `FORM`, a big-endian size, then `AIFF` or `AIFC` (else `NotAudio`); chunks in any order, unknown
/// ones skipped, an odd size padded to even; the walk stops once `COMM` and `SSND` are found; a duplicate before that
/// is refused; no `COMM` is `MissingFormat`; at most 4,096 chunks; the FORM size + 8 or the file's end, whichever is
/// first, ends the walk (a mismatch is a note).
#[test]
fn the_form_walk() {
    let c = || chunk(b"COMM", comm(1, 1, 16, ext(48_000.0), None));
    let s = || chunk(b"SSND", ssnd(0, 0, &7i16.to_be_bytes()));
    let odd = || chunk(b"ANNO", vec![1, 2, 3]);
    let d = decode(&form_with(b"AIFF", None, &[odd(), s(), odd(), c()]), 2).unwrap();
    assert_eq!(d.samples, [7.0 / 32_768.0]);
    assert!(
        decode(
            &form_with(
                b"AIFF",
                None,
                &[
                    Chunk {
                        pad: false,
                        ..odd()
                    },
                    c(),
                    s()
                ]
            ),
            2
        )
        .is_err(),
        "unpadded"
    );
    assert!(
        decode(&form_with(b"AIFF", None, &[c(), s(), c()]), 2).is_ok(),
        "after both, the walk stops"
    );
    assert_eq!(
        err(&form_with(b"AIFF", None, &[c(), c(), s()])),
        DecodeError::DuplicateChunk(*b"COMM")
    );
    assert_eq!(
        err(&form_with(b"AIFF", None, &[s(), s(), c()])),
        DecodeError::DuplicateChunk(*b"SSND")
    );
    assert_eq!(
        err(&form_with(b"AIFF", None, &[s()])),
        DecodeError::MissingFormat
    );
    assert_eq!(
        err(&form_with(b"ILBM", None, &[c(), s()])),
        DecodeError::NotAudio
    );
    let walk = |junk: usize| {
        form_with(
            b"AIFF",
            None,
            &(0..junk)
                .map(|_| chunk(b"junk", vec![]))
                .chain([c(), s()])
                .collect::<Vec<_>>(),
        )
    };
    assert!(decode(&walk(4_094), 2).is_ok());
    assert_eq!(err(&walk(4_095)), DecodeError::TooManyChunks);
    let long = form_with(b"AIFF", Some(100_000), &[c(), s()]);
    assert!(
        decode(&long, 2)
            .unwrap()
            .header
            .notes
            .container_size_mismatch
    );
    assert!(
        !decode(&form_with(b"AIFF", None, &[c(), s()]), 2)
            .unwrap()
            .header
            .notes
            .container_size_mismatch
    );
    let short = form_with(b"AIFF", Some(4 + 8 + 18), &[c(), s()]);
    assert_eq!(
        err(&short),
        DecodeError::MissingData,
        "a chunk past the FORM size isn't walked"
    );
}

/// Channels are planar, at most `keep`.
#[test]
fn planar_channels() {
    let data: Vec<u8> = (0..30i16).flat_map(|v| (v * 1_000).to_be_bytes()).collect();
    let d = decode(&file(None, 3, 16, &data), 2).unwrap();
    assert_eq!((d.channels, d.frames), (2, 10));
    for t in 0..10 {
        assert_eq!(
            d.channel(0)[t],
            f32::from((3 * t as i16) * 1_000) / 32_768.0
        );
        assert_eq!(
            d.channel(1)[t],
            f32::from((3 * t as i16 + 1) * 1_000) / 32_768.0
        );
    }
}
