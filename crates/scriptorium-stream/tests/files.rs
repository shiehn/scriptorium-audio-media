//! Streaming a file gives the same samples as decoding it whole.
#![cfg(all(not(target_family = "wasm"), feature = "fs"))]

use scriptorium_codec::{
    DecodeError, SampleFormat, Source, decode_frames, encode_wav, parse_header,
};
use scriptorium_stream::*;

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

/// A WAV file with `frames` frames. `tag` is 1 for integers and 3 for floats.
fn wav(tag: u16, bytes: u16, channels: u16, frames: usize) -> Vec<u8> {
    let samples = frames * usize::from(channels);
    let mut data = Vec::new();
    for i in 0..samples {
        let value = ((i * 7919) % 2001) as f64 / 1000.0 - 1.0;
        match (tag, bytes) {
            (3, 4) => data.extend((value as f32).to_le_bytes()),
            (3, _) => data.extend(value.to_le_bytes()),
            _ => data.extend((0..usize::from(bytes)).map(|b| (i * 31 + b * 101 + i / 256) as u8)),
        }
    }
    data.resize(data.len().next_multiple_of(2), 0);
    let size = samples * usize::from(bytes);
    let block = channels * bytes;
    let mut out = b"RIFF".to_vec();
    out.extend((36 + data.len() as u32).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(tag.to_le_bytes());
    out.extend(channels.to_le_bytes());
    out.extend(8000u32.to_le_bytes());
    out.extend((8000 * u32::from(block)).to_le_bytes());
    out.extend(block.to_le_bytes());
    out.extend((bytes * 8).to_le_bytes());
    out.extend(b"data");
    out.extend((size as u32).to_le_bytes());
    out.extend(data);
    out
}

/// The first two channels, or the only one twice as silence.
fn whole(bytes: &[u8]) -> [Vec<u32>; 2] {
    let mut source = Mem(bytes.to_vec());
    let header = parse_header(&mut source).unwrap();
    let frames = header.frames as usize;
    let (mut a, mut b) = (vec![0.0f32; frames], vec![0.0f32; frames]);
    let from = header.data_offset as usize;
    let raw = &bytes[from..from + frames * header.format.frame_bytes()];
    let kept = usize::from(header.format.channels).min(2);
    let _ = decode_frames(&header.format, raw, &mut [&mut a[..], &mut b[..]][..kept]);
    [a, b].map(|c| c.into_iter().map(f32::to_bits).collect())
}

/// Plays to the end. `late` runs when the source says "not yet".
fn streamed<S: Frames>(source: S, mut late: impl FnMut(&mut S)) -> [Vec<u32>; 2] {
    let config = Config {
        seconds: 0.1,
        ..Config::default()
    };
    let (mut reader, mut feeder) = stream(source, config).unwrap();
    let mut heard = [Vec::new(), Vec::new()];
    while reader.state() != State::Ended {
        loop {
            match feeder.fill().unwrap().again {
                Again::Now => {}
                Again::NotYet => late(feeder.source_mut()),
                _ => break,
            }
        }
        let (mut a, mut b) = ([0.0f32; 53], [0.0f32; 53]);
        let n = reader.read(&mut [&mut a[..], &mut b[..]]).played;
        heard[0].extend(a[..n].iter().map(|s| s.to_bits()));
        heard[1].extend(b[..n].iter().map(|s| s.to_bits()));
    }
    assert_eq!(reader.counters(), Counters::default());
    heard
}

#[test]
fn every_encoding_is_bit_exact() {
    for (tag, bytes) in [(1, 1), (1, 2), (1, 3), (1, 4), (3, 4), (3, 8)] {
        for channels in [1, 2, 5] {
            let file = wav(tag, bytes, channels, 3001);
            for read_bytes in [40, 1000, DEFAULT_READ_BYTES] {
                let source = FileFrames::open(Mem(file.clone()), 2, read_bytes);
                let source = source.map_err(|(_, e)| e).unwrap();
                let same = streamed(source, |_| panic!("not yet")) == whole(&file);
                assert!(
                    same,
                    "tag {tag}, {bytes} bytes, {channels} channels, {read_bytes}"
                );
            }
        }
    }
}

/// Adds at most `n` of the bytes that are wanted.
fn deliver(pieces: &mut Pieces, file: &[u8], n: usize) {
    let range = pieces.wanted().expect("stuck: nothing is wanted");
    let (start, end) = (range.start as usize, range.end as usize);
    let taken = pieces
        .push(range.start, &file[start..end.min(start + n)])
        .unwrap();
    assert!(taken > 0, "stuck: no room");
}

#[test]
fn pieces_give_the_same_samples() {
    let file = wav(1, 3, 2, 5000);
    for n in [1, 7, 100, 5000] {
        let mut pieces = Pieces::new(file.len() as u64, 1200);
        let source = loop {
            match FileFrames::open(pieces, 2, 600) {
                Ok(source) => break source,
                Err((mut back, StreamError::NotYet)) => {
                    deliver(&mut back, &file, n);
                    pieces = back;
                }
                Err((_, e)) => panic!("{e}"),
            }
        };
        let heard = streamed(source, |s| deliver(s.bytes_mut(), &file, n));
        assert!(heard == whole(&file), "pieces of {n}");
    }
}

#[test]
fn pieces_refuse_bytes_out_of_order() {
    let mut pieces = Pieces::new(1000, 100);
    assert_eq!(pieces.wanted(), Some(0..100));
    assert_eq!(pieces.push(50, &[0; 10]), Err(OutOfOrder));
    assert_eq!(pieces.push(0, &[1; 60]), Ok(60));
    let late = Err(DecodeError::Read(std::io::ErrorKind::WouldBlock));
    assert_eq!(pieces.read_exact_at(700, &mut [0; 10]), late);
    assert_eq!(pieces.wanted(), Some(700..800));
    assert_eq!(pieces.push(700, &[2; 10]), Ok(10));
    let mut buf = [0; 10];
    assert_eq!(pieces.read_exact_at(700, &mut buf), Ok(()));
    assert_eq!(buf, [2; 10]);
    assert_eq!(
        pieces.read_exact_at(5, &mut buf),
        Ok(()),
        "the first window is kept"
    );
    let end = Err(DecodeError::UnexpectedEof { offset: 995 });
    assert_eq!(pieces.read_exact_at(995, &mut buf), end);
}

/// Two places in one window must not block each other.
#[test]
fn a_read_behind_a_missing_one_does_not_stop_the_download() {
    let mut pieces = Pieces::new(1000, 100);
    assert_eq!(pieces.push(0, &[1; 100]), Ok(100));
    assert!(pieces.read_exact_at(95, &mut [0; 10]).is_err());
    assert!(pieces.read_exact_at(0, &mut [0; 10]).is_ok());
    assert_eq!(pieces.wanted(), Some(100..195));
    assert!(pieces.push(100, &[1; 50]).unwrap() > 0);
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_file_cut_short_while_it_plays_is_a_fault() {
    let path = std::env::temp_dir().join(format!("scriptorium-cut-{}.wav", std::process::id()));
    let side: Vec<f32> = (0..48_000).map(|i| (i % 100) as f32 / 100.0).collect();
    let bytes = encode_wav(&[&side[..], &side[..]], 48_000, SampleFormat::I24).unwrap();
    std::fs::write(&path, &bytes).unwrap();

    let file = FsSource::open(&path).unwrap();
    let source = FileFrames::open(file, 2, 4096).map_err(|(_, e)| e).unwrap();
    assert!(streamed(source, |_| panic!("not yet")) == whole(&bytes));

    let file = FsSource::open(&path).unwrap();
    let source = FileFrames::open(file, 2, 4096).map_err(|(_, e)| e).unwrap();
    let config = Config {
        seconds: 0.1,
        ..Config::default()
    };
    let (mut reader, mut feeder) = stream(source, config).unwrap();
    feeder.fill().unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(10_000)
        .unwrap();
    let mut errors = 0;
    while !matches!(reader.state(), State::Failed(_)) {
        errors += usize::from(feeder.fill().is_err());
        let mut left = [0.0f32; 64];
        reader.read(&mut [&mut left[..]]);
        assert_ne!(reader.state(), State::Ended);
    }
    assert_eq!(errors, 1);
    let _ = std::fs::remove_file(&path);
}
