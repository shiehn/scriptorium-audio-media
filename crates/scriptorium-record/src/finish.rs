//! An open take, and the steps that finish it. Recording and recovery share
//! them. Each step can be repeated without harm.
#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use crate::log::{Log, MAX_GAPS, Phase, State};
use crate::mutant::{Mutant, on};
use crate::names::{Id, final_name};
use crate::report::{Gap, Report};
use crate::storage::{FlushKind, Storage, StorageFile, write_all};
use crate::wav::Wav;

#[derive(Clone, Copy)]
enum Next {
    Header,
    Name,
    Folder,
    Done,
}

pub(crate) struct Take<S: Storage> {
    pub folder: PathBuf,
    pub id: Id,
    /// Where the sound is now.
    pub path: PathBuf,
    /// `None` once the take is finished.
    pub sound: Option<S::File>,
    /// `None` if there is none, or it failed.
    pub log: Option<Log<S::File>>,
    pub log_ok: bool,
    pub wav: Wav,
    pub rate: u32,
    pub started: Option<i64>,
    pub state: State,
    pub gaps: Vec<Gap>,
    /// The log, or our memory, covers every frame of the file.
    pub covered: bool,
    pub kept_name: bool,
    next: Next,
}

impl<S: Storage> Take<S> {
    pub(crate) fn new(folder: &Path, id: Id, sound: S::File, wav: Wav, rate: u32) -> Self {
        Self {
            folder: folder.to_path_buf(),
            path: folder.join(id.part()),
            id,
            sound: Some(sound),
            log: None,
            log_ok: false,
            wav,
            rate,
            started: None,
            state: State::new(),
            gaps: Vec::new(),
            covered: false,
            kept_name: false,
            next: Next::Header,
        }
    }

    pub(crate) fn sound(&mut self) -> io::Result<&mut S::File> {
        self.sound
            .as_mut()
            .ok_or_else(|| io::Error::other("the take is already closed"))
    }

    /// Writes gaps and state to the log, and flushes it if a gap was added or
    /// `must_flush`. A log that fails is given up; the sound goes on.
    pub(crate) fn save_log(&mut self, must_flush: bool, kind: FlushKind) {
        self.state.gap_count = self.state.gap_count.max(self.gaps.len() as u64);
        let Some(log) = self.log.as_mut() else {
            return;
        };
        let result = log.put_gaps(&self.gaps).and_then(|added| {
            log.put_state(&self.state)?;
            if (added && !on(Mutant::GapsAfterHeader)) || must_flush {
                log.flush(kind)?;
            }
            Ok(())
        });
        if result.is_err() {
            self.log = None;
            self.log_ok = false;
        }
    }

    /// Goes on from the step that failed last time, if any.
    pub(crate) fn finish(&mut self, storage: &S) -> io::Result<Report> {
        loop {
            match self.next {
                Next::Header => {
                    // A failed flush may have dropped the header: write again.
                    if self.put_final_header().is_err() {
                        self.put_final_header()?;
                    }
                    self.next = Next::Name;
                }
                Next::Name => {
                    self.publish(storage)?;
                    self.next = Next::Folder;
                }
                Next::Folder => {
                    if !on(Mutant::NoFolderFlushAtEnd) {
                        storage.flush_folder(&self.folder)?;
                    }
                    self.next = Next::Done;
                }
                Next::Done => {
                    self.state.phase = Phase::Done;
                    self.save_log(false, FlushKind::Full);
                    self.sound = None;
                    self.log = None;
                    return Ok(self.report());
                }
            }
        }
    }

    fn put_final_header(&mut self) -> io::Result<()> {
        let header = self.wav.header(self.state.frames);
        let sound = self.sound()?;
        write_all(sound, 0, &header).map_err(|(_, e)| e)?;
        if !on(Mutant::RenameBeforeHeaderFlush) {
            sound.flush(FlushKind::Full)?;
        }
        Ok(())
    }

    fn publish(&mut self, storage: &S) -> io::Result<()> {
        // Only saves attempts: the rename itself refuses a name that is taken.
        let taken: HashSet<String> = storage
            .list(&self.folder)
            .unwrap_or_default()
            .iter()
            .map(|name| name.to_string_lossy().to_lowercase())
            .collect();
        // A name from an interrupted finish comes first: the rename may
        // already be half done.
        let earlier = Some(self.state.name.clone()).filter(|name| !name.is_empty());
        let wanted = self.id.name.clone();
        let fresh = (1..10_000)
            .map(|number| final_name(&wanted, number))
            .filter(|name| !taken.contains(&name.to_lowercase()));
        for name in earlier.into_iter().chain(fresh) {
            let to = self.folder.join(&name);
            self.state.phase = Phase::Finishing;
            self.state.name = name;
            self.save_log(!on(Mutant::IntentNotFlushed), FlushKind::Full);
            let from = self.path.clone();
            match storage.publish(self.sound()?, &from, &to) {
                Ok(()) => {
                    self.path = to;
                    return Ok(());
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) if e.kind() == ErrorKind::Unsupported => {
                    self.kept_name = true;
                    self.state.name = self.id.part();
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        Err(ErrorKind::AlreadyExists.into())
    }

    pub(crate) fn report(&self) -> Report {
        let state = &self.state;
        Report {
            path: self.path.clone(),
            renamed: !self.kept_name && state.name != final_name(&self.id.name, 1),
            kept_temporary_name: self.kept_name,
            frames: state.frames,
            sample_rate: self.rate,
            started_unix_ms: self.started,
            ended: state.ended,
            gaps: self.gaps.clone(),
            gaps_complete: self.covered
                && (state.gap_count <= MAX_GAPS as u64
                    || state.gap_count == self.gaps.len() as u64),
            peak: self.covered.then_some(state.peak),
            non_finite: self.covered.then_some(state.non_finite),
            missing_frames: state.missing,
            final_gap_frames: state.final_gap,
            unproven_bytes: state.unproven,
            log_ok: self.log_ok,
            log: self.folder.join(self.id.log()),
        }
    }
}
