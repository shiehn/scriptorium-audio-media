//! `get_or_decode`, with small 16-bit WAV files.

use std::convert::Infallible;

use scriptorium_codec::DecodeError;
use scriptorium_store::{FileError, LoadError, NoRoom, Store};

/// Interleaved 16-bit PCM at 48 kHz.
fn wav(channels: u16, samples: &[i16]) -> Vec<u8> {
    let data_len = u32::try_from(samples.len() * 2).unwrap();
    let mut file = Vec::new();
    file.extend(b"RIFF");
    file.extend((36 + data_len).to_le_bytes());
    file.extend(b"WAVEfmt ");
    file.extend(16_u32.to_le_bytes());
    file.extend(1_u16.to_le_bytes());
    file.extend(channels.to_le_bytes());
    file.extend(48_000_u32.to_le_bytes());
    file.extend((48_000 * u32::from(channels) * 2).to_le_bytes());
    file.extend((channels * 2).to_le_bytes());
    file.extend(16_u16.to_le_bytes());
    file.extend(b"data");
    file.extend(data_len.to_le_bytes());
    file.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
    file
}

fn read(file: Vec<u8>) -> impl FnOnce() -> Result<Vec<u8>, Infallible> {
    move || Ok(file)
}

fn near(samples: Option<&[f32]>, expected: &[f32]) -> bool {
    samples.is_some_and(|samples| {
        samples.len() == expected.len()
            && samples
                .iter()
                .zip(expected)
                .all(|(a, b)| (a - b).abs() < 0.001)
    })
}

#[test]
fn decodes_and_keeps_the_chosen_channels() {
    let store = Store::new(None);
    let file = wav(2, &[16_384, -16_384, 0, 8_192]);
    let stereo = store
        .get_or_decode(&"stereo", 8, read(file.clone()))
        .unwrap();
    assert_eq!((stereo.channel_count(), stereo.rate()), (2, 48_000.0));
    assert!(near(stereo.channel(0), &[0.5, 0.0]));
    assert!(near(stereo.channel(1), &[-0.5, 0.25]));

    let mono = store.get_or_decode(&"mono", 1, read(file)).unwrap();
    assert_eq!((mono.channel_count(), mono.frames()), (1, 2));
    assert!(near(mono.channel(0), &[0.5, 0.0]));
    assert_eq!(store.stats().bytes_used, 16 + 8);
}

#[test]
fn a_file_with_more_than_eight_channels_is_refused() {
    let store = Store::new(None);
    let result = store.get_or_decode(&"a", usize::MAX, read(wav(10, &[0; 10])));
    assert!(matches!(
        result,
        Err(LoadError::Load(FileError::Decode(
            DecodeError::UnsupportedChannels(10)
        )))
    ));
    assert_eq!(store.stats().bytes_used, 0);
}

#[test]
fn a_file_without_samples_is_an_empty_sound() {
    let store = Store::new(Some(0));
    let handle = store.get_or_decode(&"a", 2, read(wav(1, &[]))).unwrap();
    assert_eq!(handle.frames(), 0);
}

#[test]
fn a_stored_sound_is_not_read_again() {
    let store = Store::new(None);
    store.get_or_decode(&"a", 1, read(wav(1, &[1]))).unwrap();
    let again = store.get_or_decode(&"a", 1, || -> Result<Vec<u8>, ()> {
        panic!("read ran for a stored sound")
    });
    assert!(again.is_ok());
}

#[test]
fn a_file_that_does_not_fit_is_refused() {
    let store = Store::new(Some(8));
    let refused = store.get_or_decode(&"a", 1, read(wav(1, &[0; 3])));
    assert!(matches!(
        refused,
        Err(LoadError::NoRoom(NoRoom {
            needed: 12,
            free: 8
        }))
    ));
    assert_eq!(store.stats().bytes_used, 0);
    assert!(store.get_or_decode(&"b", 1, read(wav(1, &[0; 2]))).is_ok());
}

#[test]
fn bad_files_and_failed_reads_are_reported() {
    let store = Store::new(Some(100));
    let junk = store.get_or_decode(&"a", 2, read(b"not a sound file".to_vec()));
    assert!(matches!(junk, Err(LoadError::Load(FileError::Decode(_)))));
    let missing = store.get_or_decode(&"a", 2, || Err::<Vec<u8>, _>("missing"));
    assert!(matches!(
        missing,
        Err(LoadError::Load(FileError::Read("missing")))
    ));
    let stats = store.stats();
    assert_eq!((stats.bytes_used, stats.sounds), (0, 0));
}
