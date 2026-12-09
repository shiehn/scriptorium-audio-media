//! Starting a take, and writing it.
//!
//! Each period: write sound, flush it, write the log, write the header. The
//! next period's flush carries the header to the disk.
#![forbid(unsafe_code)]

use std::hash::{BuildHasher, RandomState};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use crate::finish::Take;
use crate::log::{Identity, LOG_LEN, Log};
use crate::mutant::{Mutant, on};
use crate::names::Id;
use crate::options::{FlushPolicy, StartError, TakeOptions};
use crate::report::{Ended, FinishError, Gap, GapCause, Report};
use crate::ring::{self, MAX_CHANNELS, Piece, Reader, RingConfig, Shared, Tap};
use crate::storage::{FlushKind, Flushed, Storage, StorageFile, is_full, write_all};
use crate::wav::Wav;

/// Frames encoded in one go.
const CHUNK: usize = 1024;
const MARKS: usize = 1024;
/// Space is reserved this far ahead.
const AHEAD: Duration = Duration::from_secs(10);
/// Sound between two looks at the free space.
const LOOK: Duration = Duration::from_secs(5);
const UNKNOWN: u64 = u64::MAX;

/// Creates the files, flushes them, and returns the two halves.
///
/// Blocks on the disk: do not call it on the audio thread.
pub fn start<S: Storage>(
    storage: S,
    options: &TakeOptions,
) -> Result<(Tap, Writer<S>), StartError> {
    ring::free_unused();
    let plan = options.plan()?;
    let channels = usize::from(options.channels);
    let new_wav = || {
        Wav::new(options.channels, options.sample_rate, options.format)
            .ok_or(StartError::InvalidOption("format"))
    };
    let wav = new_wav()?;
    let stage = plan.period * wav.frame;
    let identity = Identity {
        channels: options.channels,
        rate: options.sample_rate,
        format: options.format,
        stage: stage as u64,
        started: options.started_unix_ms,
    };
    let folder = if options.folder.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        options.folder.clone()
    };

    let mut tries = 0;
    let (id, sound, log) = loop {
        let id = Id {
            name: options.name.clone(),
            take: RandomState::new().hash_one((options.started_unix_ms, tries)),
            origin: options.origin.short(),
        };
        match create_files(&storage, &folder, &id, &wav.header(0), &identity) {
            Ok((sound, log)) => break (id, sound, log),
            // Another take has this number, or a recovery got to the new file
            // first.
            Err(e)
                if tries < 8
                    && matches!(e.kind(), ErrorKind::AlreadyExists | ErrorKind::WouldBlock) =>
            {
                tries += 1;
            }
            Err(e) if is_full(&e) => return Err(StartError::NotEnoughSpace),
            Err(e) => return Err(StartError::Io(e)),
        }
    };

    let (tap, reader) = ring::ring(&RingConfig {
        channels,
        capacity: plan.capacity,
        max_block: options.max_block,
        gap_limit: plan.gap_limit,
        marks: MARKS,
        #[cfg(test)]
        mutant: None,
    });
    let full_every = match options.flush {
        FlushPolicy::Full => 0,
        FlushPolicy::Barrier { full_every } => options.frames(full_every),
    };
    let frame = wav.frame;
    let mut take = Take::new(&folder, id, sound, wav, options.sample_rate);
    take.log = Some(log);
    take.log_ok = true;
    take.covered = true;
    take.started = Some(options.started_unix_ms);
    let writer = Writer {
        storage,
        reader,
        board: Arc::new(Board::default()),
        take,
        channels,
        scratch: vec![vec![0.0; CHUNK]; channels],
        // One more for a closing byte.
        stage: vec![0; stage + 1],
        stage_len: stage,
        fill: 0,
        pad: 0,
        quiet: 0,
        gap_limit: plan.gap_limit,
        full_every,
        since_full: 0,
        can_reserve: true,
        reserved: 0,
        ahead: options.frames(AHEAD) * frame as u64,
        look_every: options.frames(LOOK),
        since_look: UNKNOWN,
        announced: false,
        landed: false,
        periods: 0,
        phase: Phase::Recording,
    };
    Ok((tap, writer))
}

type Files<F> = (F, Log<F>);

fn create_files<S: Storage>(
    storage: &S,
    folder: &Path,
    id: &Id,
    header: &[u8],
    identity: &Identity,
) -> io::Result<Files<S::File>> {
    let part = folder.join(id.part());
    let log_path = folder.join(id.log());
    let mut sound = storage.create(&part)?;
    // From here on, a failure removes what was made. There is no sound yet.
    let log = match storage.create(&log_path) {
        Ok(file) => Log::create(file, id.take, identity).map_err(|(file, error)| {
            let _ = storage.remove(file, &log_path);
            error
        }),
        Err(error) => Err(error),
    };
    let mut log = match log {
        Ok(log) => log,
        Err(error) => {
            let _ = storage.remove(sound, &part);
            return Err(error);
        }
    };
    let result = write_all(&mut sound, 0, header)
        .map_err(|(_, e)| e)
        .and_then(|()| log.flush(FlushKind::Full))
        .and_then(|()| sound.flush(FlushKind::Full))
        .and_then(|_| {
            if on(Mutant::NoFolderFlushAtStart) {
                return Ok(());
            }
            storage.flush_folder(folder)
        });
    match result {
        Ok(()) => Ok((sound, log)),
        Err(error) => {
            let _ = storage.remove(sound, &part);
            let _ = storage.remove(log.into_file(), &log_path);
            Err(error)
        }
    }
}

/// How long a take with these options could be. `None` if unknown.
///
/// It does not know a file system's own limit, such as 4 GB on FAT32.
pub fn room_for<S: Storage>(storage: &S, options: &TakeOptions) -> io::Result<Option<Duration>> {
    let invalid = || io::Error::from(ErrorKind::InvalidInput);
    options.plan().map_err(|_| invalid())?;
    let wav =
        Wav::new(options.channels, options.sample_rate, options.format).ok_or_else(invalid)?;
    let free = storage.free_space(&options.folder)?;
    Ok(free.map(|free| {
        let sound = free.saturating_sub(LOG_LEN as u64 + wav.header_len);
        time(sound / wav.frame as u64, options.sample_rate)
    }))
}

fn time(frames: u64, rate: u32) -> Duration {
    Duration::from_secs_f64(frames as f64 / f64::from(rate.max(1)))
}

fn reason(error: &io::Error) -> Ended {
    if is_full(error) {
        Ended::DiskFull
    } else {
        Ended::WriteFailed
    }
}

/// What one call of [`Writer::poll`] did.
#[derive(Debug)]
pub enum Step {
    /// Nothing more to do now.
    Idle,
    /// More is waiting.
    Busy,
    /// The take has ended. Tell the user now; later polls finish the file.
    Stopping(Ended),
    /// The file is finished. Repeated by later calls.
    Finished(Report),
    /// Not finished. Nothing was deleted. Retry, or leave it for recovery.
    Unfinished(FinishError),
}

enum Phase {
    Recording,
    Closing,
    Finished(Report),
    Failed(FinishError),
}

/// What monitors can see.
struct Board {
    written: AtomicU64,
    safe: AtomicU64,
    /// Frames that still fit on the disk.
    room: AtomicU64,
    space_low: AtomicBool,
    weak_flush: AtomicBool,
    log_failed: AtomicBool,
    ended: AtomicU32,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            written: AtomicU64::new(0),
            safe: AtomicU64::new(0),
            room: AtomicU64::new(UNKNOWN),
            space_low: AtomicBool::new(false),
            weak_flush: AtomicBool::new(false),
            log_failed: AtomicBool::new(false),
            ended: AtomicU32::new(0),
        }
    }
}

/// The writing half. Run it on any thread except the audio thread.
///
/// Dropping it before [`Step::Finished`] leaves the take for recovery.
pub struct Writer<S: Storage> {
    storage: S,
    reader: Reader,
    board: Arc<Board>,
    take: Take<S>,
    channels: usize,
    scratch: Vec<Vec<f32>>,
    /// Encoded sound that is not proven to be on the disk. Kept until it is.
    stage: Vec<u8>,
    stage_len: usize,
    fill: usize,
    /// 1 if a closing byte follows the staged sound.
    pad: usize,
    /// Silent frames still to be written for the current gap.
    quiet: u64,
    gap_limit: u64,
    /// Frames between full flushes; 0 if every flush is full.
    full_every: u64,
    since_full: u64,
    can_reserve: bool,
    reserved: u64,
    ahead: u64,
    look_every: u64,
    since_look: u64,
    announced: bool,
    landed: bool,
    periods: u64,
    phase: Phase,
}

impl<S: Storage> Writer<S> {
    /// Does the work that is ready, at most one period of sound. May block on
    /// the disk. Call it about every 50 ms, and again at once after
    /// [`Step::Busy`].
    pub fn poll(&mut self) -> Step {
        match &self.phase {
            Phase::Recording => self.record(),
            Phase::Closing => self.close(),
            Phase::Finished(report) => Step::Finished(report.clone()),
            Phase::Failed(error) => Step::Unfinished(error.clone()),
        }
    }

    /// After [`Step::Unfinished`]: tries again from the step that failed.
    /// Otherwise the same as [`poll`](Self::poll).
    pub fn retry_finish(&mut self) -> Step {
        if matches!(self.phase, Phase::Failed(_)) {
            self.phase = Phase::Closing;
        }
        self.poll()
    }

    /// A view of this take for other threads.
    pub fn monitor(&self) -> Monitor {
        Monitor {
            ring: self.reader.shared(),
            board: Arc::clone(&self.board),
            rate: self.take.rate,
        }
    }

    fn staged(&self) -> u64 {
        (self.fill / self.take.wav.frame) as u64
    }

    fn record(&mut self) -> Step {
        loop {
            let room = (self.stage_len - self.fill) / self.take.wav.frame;
            if room == 0 {
                return self.commit();
            }
            let room = room.min(CHUNK);
            let frames = if self.quiet > 0 {
                let n = room.min(usize::try_from(self.quiet).unwrap_or(room));
                for channel in &mut self.scratch {
                    channel[..n].fill(0.0);
                }
                self.quiet -= n as u64;
                n
            } else {
                match self.reader.next(&mut self.scratch, room) {
                    Piece::Nothing => return Step::Idle,
                    Piece::Samples(n) => {
                        self.measure(n);
                        n
                    }
                    Piece::Lost(lost) => {
                        self.add_gap(&lost);
                        continue;
                    }
                    Piece::End(why) => {
                        self.take.state.ended = why;
                        self.phase = Phase::Closing;
                        return self.announce(why);
                    }
                }
            };
            if let Err(error) = self.encode(frames) {
                return self.stop_hard(&error);
            }
        }
    }

    fn measure(&mut self, frames: usize) {
        let state = &mut self.take.state;
        for sample in self.scratch.iter().flat_map(|c| &c[..frames]) {
            if sample.is_finite() {
                state.peak = state.peak.max(sample.abs());
            } else {
                state.non_finite += 1;
            }
        }
    }

    fn add_gap(&mut self, lost: &ring::Lost) {
        let total = ring::sum(lost);
        if total > self.gap_limit {
            // The tap has ended the take here. No silence is written.
            self.take.state.final_gap = total;
            return;
        }
        let mut at = self.take.state.frames + self.staged();
        for (cause, frames) in GapCause::ALL.into_iter().zip(*lost) {
            if frames > 0 {
                self.take.gaps.push(Gap { at, frames, cause });
                at += frames;
            }
        }
        self.quiet = total;
    }

    /// Encodes the first frames of `scratch` into the stage.
    fn encode(&mut self, frames: usize) -> io::Result<()> {
        let end = self.fill + frames * self.take.wav.frame;
        let scratch = &self.scratch;
        let view: [&[f32]; MAX_CHANNELS] =
            std::array::from_fn(|c| scratch.get(c).map_or(&[][..], |s| &s[..frames]));
        self.take
            .wav
            .encode(&view[..self.channels], &mut self.stage[self.fill..end])?;
        self.fill = end;
        Ok(())
    }

    /// Reports the end of the take, once.
    fn announce(&mut self, why: Ended) -> Step {
        self.board.ended.store(why.code(), Relaxed);
        if std::mem::replace(&mut self.announced, true) {
            Step::Busy
        } else {
            Step::Stopping(why)
        }
    }

    /// Nothing more can be written: give up the buffer, finish what landed.
    fn stop_hard(&mut self, error: &io::Error) -> Step {
        let why = reason(error);
        self.take.state.missing += self.reader.discard();
        self.take.state.ended = why;
        self.quiet = 0;
        self.phase = Phase::Closing;
        self.announce(why)
    }

    fn fail(&mut self, error: &io::Error) -> Step {
        let error = FinishError::new(error, &self.take.path, self.take.state.frames);
        self.phase = Phase::Failed(error.clone());
        Step::Unfinished(error)
    }

    /// One full period.
    fn commit(&mut self) -> Step {
        self.periods += 1;
        self.look_ahead();
        let kind = self.flush_kind();
        let total = self.take.state.frames + self.staged();
        if on(Mutant::HeaderBeforeSound) {
            let _ = self.put_header(total);
        }
        if let Err(error) = self.write_stage() {
            return self.stop_hard(&error);
        }
        if on(Mutant::TwoPeriodsUnflushed) && self.periods % 2 == 1 {
            self.take.state.frames = total;
            self.fill = 0;
            return Step::Busy;
        }
        let trouble = match self.flush_stage(kind) {
            Ok(trouble) => trouble,
            Err(error) => {
                let _ = self.stop_hard(&error);
                return self.fail(&error);
            }
        };

        // The sound is stored. Only now may anything claim it. The log goes
        // first, so that every gap in claimed sound is known.
        self.take.state.frames = total;
        self.fill = 0;
        if !on(Mutant::GapsAfterHeader) {
            self.take.save_log(false, kind);
        }
        if !on(Mutant::HeaderBeforeSound)
            && let Err(error) = self.put_header(total)
        {
            return self.stop_hard(&error);
        }
        if on(Mutant::GapsAfterHeader) {
            self.take.save_log(false, kind);
        }
        self.board.safe.store(total, Relaxed);
        self.board.log_failed.store(!self.take.log_ok, Relaxed);

        // A flush failed but a second try worked. Do not trust this disk for
        // longer, but save what is in the buffer.
        if let Some(error) = trouble {
            let why = reason(&error);
            if self.reader.close(why) {
                return self.announce(why);
            }
        }
        Step::Busy
    }

    fn put_header(&mut self, frames: u64) -> io::Result<()> {
        let header = self.take.wav.header(frames);
        write_all(self.take.sound()?, 0, &header).map_err(|(_, e)| e)
    }

    fn flush_kind(&mut self) -> FlushKind {
        self.since_full += self.staged();
        if self.since_full < self.full_every {
            return FlushKind::Barrier;
        }
        self.since_full = 0;
        FlushKind::Full
    }

    fn look_ahead(&mut self) {
        let frame = self.take.wav.frame as u64;
        let end = self.take.wav.offset(self.take.state.frames) + self.fill as u64;
        if self.can_reserve && end + self.stage_len as u64 > self.reserved {
            let until = end + self.ahead;
            match self.take.sound().and_then(|sound| sound.reserve(until)) {
                Ok(true) => {
                    self.reserved = until;
                    self.board.space_low.store(false, Relaxed);
                }
                Err(e) if is_full(&e) => self.board.space_low.store(true, Relaxed),
                _ => self.can_reserve = false,
            }
        }
        self.since_look = self.since_look.saturating_add(self.staged());
        if self.since_look >= self.look_every {
            self.since_look = 0;
            let free = self.storage.free_space(&self.take.folder).ok().flatten();
            let room = free.map_or(UNKNOWN, |free| {
                (free + self.reserved.saturating_sub(end)) / frame
            });
            self.board.room.store(room, Relaxed);
        }
    }

    /// Writes the staged sound. On failure, keeps the whole frames that landed.
    fn write_stage(&mut self) -> io::Result<()> {
        let at = self.take.wav.offset(self.take.state.frames);
        let frame = self.take.wav.frame;
        let mut tried = false;
        loop {
            let sound = self.take.sound()?;
            match write_all(sound, at, &self.stage[..self.fill]) {
                Ok(()) => break,
                Err((_, error)) if !tried && !is_full(&error) => tried = true,
                Err((landed, error)) => {
                    let whole = landed / frame * frame;
                    self.take.state.missing += ((self.fill - whole) / frame) as u64;
                    self.fill = whole;
                    return Err(error);
                }
            }
        }
        let written = self.take.state.frames + self.staged();
        self.board.written.store(written, Relaxed);
        Ok(())
    }

    /// Flushes the staged sound. After a failed flush the system may have
    /// dropped the data and forgotten about it, so a second flush proves
    /// nothing unless the bytes are written again first.
    ///
    /// Returns the first error if the second try worked.
    fn flush_stage(&mut self, kind: FlushKind) -> io::Result<Option<io::Error>> {
        let at = self.take.wav.offset(self.take.state.frames);
        let sound = self.take.sound()?;
        let (flushed, trouble) = match sound.flush(kind) {
            Ok(flushed) => (flushed, None),
            Err(error) => {
                if !on(Mutant::TrustSecondFlush) {
                    let bytes = &self.stage[..self.fill + self.pad];
                    write_all(sound, at, bytes).map_err(|(_, e)| e)?;
                }
                (sound.flush(FlushKind::Full)?, Some(error))
            }
        };
        self.board
            .weak_flush
            .store(flushed == Flushed::Weaker, Relaxed);
        Ok(trouble)
    }

    fn close(&mut self) -> Step {
        let result = self.land().and_then(|()| self.take.finish(&self.storage));
        self.board.log_failed.store(!self.take.log_ok, Relaxed);
        match result {
            Ok(report) => {
                self.phase = Phase::Finished(report.clone());
                Step::Finished(report)
            }
            Err(error) => self.fail(&error),
        }
    }

    /// Writes and flushes the last, partly filled stage. Needs no new space if
    /// there is none: then it keeps what fits.
    fn land(&mut self) -> io::Result<()> {
        if self.landed {
            return Ok(());
        }
        if let Err(error) = self.write_stage() {
            self.take.state.ended = reason(&error);
        }
        let mut total = self.take.state.frames + self.staged();
        self.pad = 0;
        // Earlier periods are even, so an odd total has a staged frame.
        if self.take.wav.is_odd(total) && self.fill > 0 {
            let at = self.take.wav.offset(total);
            match write_all(self.take.sound()?, at, &[0]) {
                Ok(()) => {
                    self.stage[self.fill] = 0;
                    self.pad = 1;
                }
                Err((_, error)) => {
                    self.fill -= self.take.wav.frame;
                    total -= 1;
                    self.take.state.missing += 1;
                    self.take.state.ended = reason(&error);
                }
            }
        }
        // Cuts off part of a frame, and gives back the reserve. If it fails,
        // the extra bytes lie after the WAV's end and do no harm.
        let end = self.take.wav.end(total);
        let _ = self.take.sound()?.set_len(end);
        self.flush_stage(FlushKind::Full)?;
        self.take.state.frames = total;
        self.fill = 0;
        self.pad = 0;
        self.landed = true;
        self.board.written.store(total, Relaxed);
        self.board.safe.store(total, Relaxed);
        Ok(())
    }
}

/// A view for any thread except the audio thread. Never blocks, so it works
/// while the writer is stuck on the disk.
#[derive(Clone)]
pub struct Monitor {
    ring: crate::sync::Arc<Shared>,
    board: Arc<Board>,
    rate: u32,
}

impl Monitor {
    /// How the take is doing.
    pub fn status(&self) -> Status {
        let room = self.board.room.load(Relaxed);
        Status {
            buffer_fill: self.ring.fill(),
            written_frames: self.board.written.load(Relaxed),
            safe_frames: self.board.safe.load(Relaxed),
            lost_frames: self.ring.lost(),
            time_left: (room != UNKNOWN).then(|| time(room, self.rate)),
            space_low: self.board.space_low.load(Relaxed),
            weak_flush: self.board.weak_flush.load(Relaxed),
            log_ok: !self.board.log_failed.load(Relaxed),
            ended: Ended::from_code(self.board.ended.load(Relaxed)).or_else(|| self.ring.ended()),
        }
    }

    /// Ends the take from outside, for when the device is gone and the tap is
    /// no longer called. A block being pushed at this moment may be left out.
    pub fn stop(&self, why: Ended) {
        self.ring.request_stop(why);
    }
}

/// How a take is doing.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Status {
    /// 0.0 to 1.0. Warn from about 0.5.
    pub buffer_fill: f32,
    /// Frames handed to the system.
    pub written_frames: u64,
    /// Frames flushed and claimed by the header.
    pub safe_frames: u64,
    /// Frames lost so far, for any reason.
    pub lost_frames: u64,
    /// Recording time left at the current format, checked about every five
    /// seconds. `None` if unknown.
    pub time_left: Option<Duration>,
    /// Space could not be reserved: the disk is nearly full.
    pub space_low: bool,
    /// The volume lacks the flush asked for, so a weaker one is in use.
    pub weak_flush: bool,
    /// False if the log failed. The sound is not affected.
    pub log_ok: bool,
    /// Why the take ended, if it has.
    pub ended: Option<Ended>,
}
