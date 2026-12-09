//! The small file beside a take: 108 KiB, overwritten in place.
//!
//! | Offset | What |
//! |---|---|
//! | 0 | identity, written once |
//! | 4096, 8192 | two state slots, used in turn |
//! | 12288 | up to 3072 gaps of 32 bytes |
//!
//! Every record ends in a CRC-32 that also covers the take's number.
#![forbid(unsafe_code)]

use std::io;

use crate::options::TakeFormat;
use crate::report::{Ended, Gap, GapCause};
use crate::storage::{FlushKind, StorageFile, read_up_to, write_all};

const PAGE: usize = 4096;
const RECORD: usize = 512;
const GAP: usize = 32;
const GAPS_AT: usize = 3 * PAGE;
pub(crate) const MAX_GAPS: usize = 3072;
pub(crate) const LOG_LEN: usize = GAPS_AT + MAX_GAPS * GAP;
const MAGIC: u64 = u64::from_le_bytes(*b"SCRREC01");

fn crc(take: u64, bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in take.to_le_bytes().iter().chain(bytes) {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// Pads a record to `len` bytes, checksum included.
fn seal(take: u64, mut bytes: Vec<u8>, len: usize) -> Vec<u8> {
    bytes.resize(len - 4, 0);
    let sum = crc(take, &bytes);
    bytes.extend(sum.to_le_bytes());
    bytes
}

/// Takes a sealed record apart.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn open(take: u64, log: &'a [u8], at: usize, len: usize) -> Option<Self> {
        let (bytes, sum) = log.get(at..at + len)?.split_last_chunk::<4>()?;
        (crc(take, bytes) == u32::from_le_bytes(*sum)).then_some(Self(bytes))
    }

    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let (bytes, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        let bytes = self.bytes(8)?.try_into().ok()?;
        Some(u64::from_le_bytes(bytes))
    }

    fn u32(&mut self) -> Option<u32> {
        let bytes = self.bytes(4)?.try_into().ok()?;
        Some(u32::from_le_bytes(bytes))
    }
}

/// What never changes during a take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub channels: u16,
    pub rate: u32,
    pub format: TakeFormat,
    /// `B`: the most bytes of sound that are ever unflushed.
    pub stage: u64,
    pub started: i64,
}

impl Identity {
    fn encode(&self) -> Vec<u8> {
        let format: u32 = match self.format {
            TakeFormat::I16 => 1,
            TakeFormat::I24 => 2,
            TakeFormat::F32 => 3,
        };
        let mut out = MAGIC.to_le_bytes().to_vec();
        out.extend(self.stage.to_le_bytes());
        out.extend(self.started.to_le_bytes());
        out.extend(self.rate.to_le_bytes());
        out.extend(u32::from(self.channels).to_le_bytes());
        out.extend(format.to_le_bytes());
        out
    }

    fn decode(mut from: Fields<'_>) -> Option<Self> {
        if from.u64()? != MAGIC {
            return None;
        }
        Some(Self {
            stage: from.u64()?,
            started: from.u64()?.cast_signed(),
            rate: from.u32()?,
            channels: from.u32()?.try_into().ok()?,
            format: match from.u32()? {
                1 => TakeFormat::I16,
                2 => TakeFormat::I24,
                3 => TakeFormat::F32,
                _ => return None,
            },
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Recording = 1,
    /// The final header is stored; `State::name` is the name being tried.
    Finishing = 2,
    Done = 3,
    /// Seen by the user, but the sound kept its temporary name.
    Acknowledged = 4,
}

/// What changes during a take.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct State {
    pub phase: Phase,
    pub ended: Ended,
    /// Frames proven to be on the disk.
    pub frames: u64,
    pub peak: f32,
    pub non_finite: u64,
    pub gap_count: u64,
    pub missing: u64,
    pub final_gap: u64,
    pub unproven: u64,
    /// The final file name, once there is one.
    pub name: String,
}

impl State {
    pub(crate) fn new() -> Self {
        Self {
            phase: Phase::Recording,
            ended: Ended::Interrupted,
            frames: 0,
            peak: 0.0,
            non_finite: 0,
            gap_count: 0,
            missing: 0,
            final_gap: 0,
            unproven: 0,
            name: String::new(),
        }
    }

    fn encode(&self, number: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(RECORD);
        for value in [
            number,
            self.frames,
            self.non_finite,
            self.gap_count,
            self.missing,
            self.final_gap,
            self.unproven,
        ] {
            out.extend(value.to_le_bytes());
        }
        for value in [
            self.phase as u32,
            self.ended.code(),
            self.peak.to_bits(),
            self.name.len() as u32,
        ] {
            out.extend(value.to_le_bytes());
        }
        out.extend(self.name.as_bytes());
        out
    }

    fn decode(mut from: Fields<'_>) -> Option<(u64, Self)> {
        let number = from.u64()?;
        let mut state = Self::new();
        state.frames = from.u64()?;
        state.non_finite = from.u64()?;
        state.gap_count = from.u64()?;
        state.missing = from.u64()?;
        state.final_gap = from.u64()?;
        state.unproven = from.u64()?;
        state.phase = match from.u32()? {
            1 => Phase::Recording,
            2 => Phase::Finishing,
            3 => Phase::Done,
            4 => Phase::Acknowledged,
            _ => return None,
        };
        state.ended = Ended::from_code(from.u32()?)?;
        state.peak = f32::from_bits(from.u32()?);
        let len = from.u32()? as usize;
        state.name = String::from_utf8(from.bytes(len)?.to_vec()).ok()?;
        Some((number, state))
    }
}

/// An open log.
pub(crate) struct Log<F> {
    file: F,
    take: u64,
    /// The number of the next state.
    number: u64,
    gaps: usize,
}

/// A log from an earlier run.
pub(crate) struct Old<F> {
    pub log: Log<F>,
    pub identity: Option<Identity>,
    pub state: Option<State>,
    pub gaps: Vec<Gap>,
}

impl<F: StorageFile> Log<F> {
    /// Writes the whole file, so that later writes need no new space.
    pub(crate) fn create(
        mut file: F,
        take: u64,
        identity: &Identity,
    ) -> Result<Self, (F, io::Error)> {
        let mut bytes = seal(take, identity.encode(), RECORD);
        bytes.resize(LOG_LEN, 0);
        let state = seal(take, State::new().encode(0), RECORD);
        bytes[PAGE..PAGE + RECORD].copy_from_slice(&state);
        match write_all(&mut file, 0, &bytes) {
            Ok(()) => Ok(Self {
                file,
                take,
                number: 1,
                gaps: 0,
            }),
            Err((_, error)) => Err((file, error)),
        }
    }

    pub(crate) fn read(mut file: F, take: u64) -> io::Result<Old<F>> {
        let bytes = read_up_to(&mut file, 0, LOG_LEN)?;
        let identity = Fields::open(take, &bytes, 0, RECORD).and_then(Identity::decode);
        let (number, state) = [PAGE, 2 * PAGE]
            .into_iter()
            .filter_map(|at| Fields::open(take, &bytes, at, RECORD).and_then(State::decode))
            .max_by_key(|(number, _)| *number)
            .map_or((0, None), |(number, state)| (number, Some(state)));
        // The gaps speak for themselves: a state slot may be older than they are.
        let gaps: Vec<Gap> = (0..MAX_GAPS)
            .map_while(|i| {
                let mut from = Fields::open(take, &bytes, GAPS_AT + i * GAP, GAP)?;
                let gap = Gap {
                    at: from.u64()?,
                    frames: from.u64()?,
                    cause: *GapCause::ALL.get(from.u32()? as usize)?,
                };
                (from.u32()? as usize == i && gap.frames > 0).then_some(gap)
            })
            .collect();
        Ok(Old {
            log: Self {
                file,
                take,
                number: number + 1,
                gaps: gaps.len(),
            },
            identity,
            state,
            gaps,
        })
    }

    pub(crate) fn put_state(&mut self, state: &State) -> io::Result<()> {
        let at = PAGE + (self.number % 2) as usize * PAGE;
        let bytes = seal(self.take, state.encode(self.number), RECORD);
        write_all(&mut self.file, at as u64, &bytes).map_err(|(_, e)| e)?;
        self.number += 1;
        Ok(())
    }

    /// Adds the gaps that are not in the log yet. True if there were any.
    pub(crate) fn put_gaps(&mut self, all: &[Gap]) -> io::Result<bool> {
        let until = all.len().min(MAX_GAPS);
        let from = self.gaps.min(until);
        let mut bytes = Vec::new();
        for (i, gap) in all.iter().enumerate().take(until).skip(from) {
            let mut one = gap.at.to_le_bytes().to_vec();
            one.extend(gap.frames.to_le_bytes());
            one.extend((gap.cause.index() as u32).to_le_bytes());
            one.extend((i as u32).to_le_bytes());
            bytes.extend(seal(self.take, one, GAP));
        }
        if bytes.is_empty() {
            return Ok(false);
        }
        let at = (GAPS_AT + from * GAP) as u64;
        write_all(&mut self.file, at, &bytes).map_err(|(_, e)| e)?;
        self.gaps = until;
        Ok(true)
    }

    pub(crate) fn flush(&mut self, kind: FlushKind) -> io::Result<()> {
        self.file.flush(kind).map(|_| ())
    }

    pub(crate) fn into_file(self) -> F {
        self.file
    }
}
