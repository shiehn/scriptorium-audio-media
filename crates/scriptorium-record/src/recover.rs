//! Finishing takes that a crash interrupted.
//!
//! A valid header is trusted. If it is torn, everything except the last `B`
//! bytes of the file had been flushed, because the writer never has more than
//! `B` bytes unflushed. Nothing is ever cut off.
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use crate::finish::Take;
use crate::log::{Log, Old, Phase, State};
use crate::names::Id;
use crate::options::Origin;
use crate::report::{Ended, Gap, Report};
use crate::storage::{ClaimError, Storage, StorageFile, read_up_to};
use crate::wav::{self, LONGEST_HEADER, SHORTEST_HEADER, Wav};

/// What recovery found.
#[derive(Debug)]
#[non_exhaustive]
pub enum Found {
    /// An interrupted take, now finished.
    Recovered(Report),
    /// Finished earlier, but its report was never acknowledged.
    AlreadyFinished(Report),
    /// As `AlreadyFinished`, but the file is no longer there, or was changed.
    Moved(Report),
    /// Being recorded, or being recovered by another program.
    InUse(PathBuf),
    /// Ask the user whether another computer is still recording this, then
    /// call [`recover_confirmed`].
    NeedsConfirmation {
        /// The sound file.
        path: PathBuf,
        /// Why it is not certain.
        why: Doubt,
    },
    /// A leftover without sound. [`discard_empty`] removes it.
    Empty(PathBuf),
    /// Left untouched.
    NotUnderstood {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        why: String,
    },
    /// Safe to try again.
    Failed {
        /// The file.
        path: PathBuf,
        /// What the disk said.
        error: io::Error,
    },
}

/// Why a take might still be in progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Doubt {
    /// Locks on network drives are not reliable.
    NetworkDrive,
    /// Another installation made it. A sync service may have copied it here.
    OtherOrigin,
    /// This disk has no file locks.
    NoLocks,
}

/// Finishes interrupted takes in `folder`, but not in its subfolders.
///
/// Takes in progress are never touched. Safe to interrupt and run again, also
/// in several programs at once.
pub fn recover<S: Storage>(storage: &S, folder: &Path, origin: Origin) -> io::Result<Vec<Found>> {
    let folder = if folder.as_os_str().is_empty() {
        Path::new(".")
    } else {
        folder
    };
    let local = storage.is_local(folder)?;
    let names: BTreeSet<String> = storage
        .list(folder)?
        .into_iter()
        .filter_map(|name| name.into_string().ok())
        .collect();
    let mut found = Vec::new();
    for id in names.iter().filter_map(|name| Id::from_part(name)) {
        let doubt = if id.origin != origin.short() {
            Some(Doubt::OtherOrigin)
        } else if !local {
            Some(Doubt::NetworkDrive)
        } else {
            None
        };
        found.extend(match doubt {
            None => recover_one(storage, folder, &id, false),
            Some(why) => ask(storage, folder.join(id.part()), why),
        });
    }
    for id in names.iter().filter_map(|name| Id::from_log(name)) {
        if id.origin == origin.short() && !names.contains(&id.part()) {
            found.extend(read_lone_log(storage, folder, &id));
        }
    }
    Ok(found)
}

/// Finishes one take after the user confirmed that nothing is recording it.
/// Still refuses a take whose lock is visibly held.
pub fn recover_confirmed<S: Storage>(storage: &S, part: &Path) -> Found {
    let missing = |why: &str| Found::NotUnderstood {
        path: part.to_path_buf(),
        why: why.to_owned(),
    };
    match split(part) {
        Some((folder, name)) => match Id::from_part(name) {
            Some(id) => recover_one(storage, folder, &id, true)
                .unwrap_or_else(|| missing("it is no longer there, or was already dealt with")),
            None => missing("not a recording in progress"),
        },
        None => missing("not a recording in progress"),
    }
}

/// Removes a leftover that [`recover`] reported as [`Found::Empty`].
///
/// Refuses anything that holds sound, and anything on a network drive.
pub fn discard_empty<S: Storage>(storage: &S, path: &Path) -> io::Result<()> {
    let refuse = || io::Error::new(ErrorKind::InvalidInput, "not an empty leftover");
    let (folder, name) = split(path).ok_or_else(refuse)?;
    if !storage.is_local(folder)? {
        return Err(refuse());
    }
    let part_id = Id::from_part(name);
    let id = part_id
        .clone()
        .or_else(|| Id::from_log(name))
        .ok_or_else(refuse)?;
    let part = folder.join(id.part());
    let sound = match storage.claim(&part, false) {
        Ok(file) => Some(file),
        Err(ClaimError::Gone) if part_id.is_none() => None,
        Err(error) => return Err(error.into()),
    };
    let log_path = folder.join(id.log());
    let log = match storage.claim(&log_path, false) {
        Ok(file) => Some(Log::read(file, id.take)?),
        Err(ClaimError::Gone) => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(mut sound) = sound {
        let len = sound.len()?;
        if len > empty_len(&mut sound, log.as_ref())? {
            return Err(refuse());
        }
        storage.remove(sound, &part)?;
    } else if !log.as_ref().is_some_and(is_unused) {
        return Err(refuse());
    }
    if let Some(log) = log {
        storage.remove(log.log.into_file(), &log_path)?;
    }
    Ok(())
}

fn split(path: &Path) -> Option<(&Path, &str)> {
    let folder = path.parent()?;
    let folder = if folder.as_os_str().is_empty() {
        Path::new(".")
    } else {
        folder
    };
    Some((folder, path.file_name()?.to_str()?))
}

/// A log whose take never held any proven sound.
fn is_unused<F>(old: &Old<F>) -> bool {
    old.identity.is_some()
        && old
            .state
            .as_ref()
            .is_some_and(|s| s.frames == 0 && s.name.is_empty())
}

/// Files up to this length hold no sound.
fn empty_len<F: StorageFile>(sound: &mut F, log: Option<&Old<F>>) -> io::Result<u64> {
    let head = read_up_to(sound, 0, LONGEST_HEADER)?;
    let wav = shape(&head, log);
    Ok(wav.map_or(SHORTEST_HEADER, |(wav, _)| wav.header_len))
}

/// The format according to the log, or else the header.
fn shape<F>(head: &[u8], log: Option<&Old<F>>) -> Option<(Wav, u32)> {
    let (channels, rate, format) = match log.and_then(|old| old.identity) {
        Some(id) => (id.channels, id.rate, id.format),
        None => wav::parse(head).map(|c| (c.channels, c.rate, c.format))?,
    };
    Wav::new(channels, rate, format).map(|wav| (wav, rate))
}

/// The frames a header claims, if it is exactly what the codec would write.
fn claimed(wav: &Wav, head: &[u8], len: u64) -> Option<u64> {
    let frames = wav::parse(head)?.frames;
    (head.starts_with(&wav.header(frames)) && wav.end(frames) <= len).then_some(frames)
}

fn ask<S: Storage>(storage: &S, path: PathBuf, why: Doubt) -> Option<Found> {
    match storage.claim(&path, false) {
        Err(ClaimError::InUse) => Some(Found::InUse(path)),
        Err(ClaimError::Gone) => None,
        _ => Some(Found::NeedsConfirmation { path, why }),
    }
}

/// `None` if there is nothing to tell.
fn recover_one<S: Storage>(storage: &S, folder: &Path, id: &Id, confirmed: bool) -> Option<Found> {
    let path = folder.join(id.part());
    let sound = match storage.claim(&path, confirmed) {
        Ok(file) => file,
        Err(ClaimError::Gone) => return None,
        Err(ClaimError::InUse) => return Some(Found::InUse(path)),
        Err(ClaimError::NoLocks) => {
            let why = Doubt::NoLocks;
            return Some(Found::NeedsConfirmation { path, why });
        }
        Err(ClaimError::Io(error)) => return Some(Found::Failed { path, error }),
    };
    let log = match storage.claim(&folder.join(id.log()), confirmed) {
        Ok(file) => Log::read(file, id.take).ok(),
        Err(ClaimError::InUse) => return Some(Found::InUse(path)),
        Err(_) => None,
    };
    finish_one(storage, folder, id, sound, log)
        .unwrap_or_else(|error| Some(Found::Failed { path, error }))
}

fn finish_one<S: Storage>(
    storage: &S,
    folder: &Path,
    id: &Id,
    mut sound: S::File,
    log: Option<Old<S::File>>,
) -> io::Result<Option<Found>> {
    let path = folder.join(id.part());
    let len = sound.len()?;
    let head = read_up_to(&mut sound, 0, LONGEST_HEADER)?;
    if len <= empty_len(&mut sound, log.as_ref())? {
        return Ok(Some(Found::Empty(path)));
    }
    let not_understood = |why: &str| {
        Ok(Some(Found::NotUnderstood {
            path: path.clone(),
            why: why.to_owned(),
        }))
    };
    let Some((wav, rate)) = shape(&head, log.as_ref()) else {
        return not_understood("neither its header nor its log can be read");
    };
    let identity = log.as_ref().and_then(|old| old.identity);
    let frames = match (claimed(&wav, &head, len), identity) {
        (Some(frames), _) => frames,
        // An even number of frames never needs a closing byte.
        (None, Some(identity)) => {
            let flushed = (len - wav.header_len).saturating_sub(identity.stage);
            (flushed / wav.frame as u64) & !1
        }
        (None, None) => return not_understood("its header is damaged and its log is missing"),
    };

    let mut take: Take<S> = Take::new(folder, id.clone(), sound, wav, rate);
    if let (Some(old), Some(identity)) = (log, identity) {
        take.started = Some(identity.started);
        take.log_ok = old.state.is_some();
        take.log = Some(old.log);
        take.gaps = clip(old.gaps, frames);
        if let Some(state) = old.state {
            take.covered = state.frames >= frames;
            take.state = state;
        }
    }
    match take.state.phase {
        Phase::Acknowledged => return Ok(None),
        Phase::Done if take.state.name == id.part() => {
            take.kept_name = true;
            return Ok(Some(Found::AlreadyFinished(take.report())));
        }
        Phase::Recording => take.state.ended = Ended::Interrupted,
        Phase::Finishing | Phase::Done => {}
    }
    take.state.missing += take.state.frames.saturating_sub(frames);
    take.state.frames = frames;
    take.state.unproven = len - take.wav.end(frames);
    take.finish(storage)
        .map(|report| Some(Found::Recovered(report)))
}

/// Gaps within the first `frames` frames.
fn clip(gaps: Vec<Gap>, frames: u64) -> Vec<Gap> {
    gaps.into_iter()
        .filter(|gap| gap.at < frames)
        .map(|gap| Gap {
            frames: gap.frames.min(frames - gap.at),
            ..gap
        })
        .collect()
}

/// A log whose sound file no longer has its temporary name.
fn read_lone_log<S: Storage>(storage: &S, folder: &Path, id: &Id) -> Option<Found> {
    let path = folder.join(id.log());
    let file = match storage.claim(&path, true) {
        Ok(file) => file,
        Err(ClaimError::InUse) => return Some(Found::InUse(path)),
        Err(ClaimError::Io(error)) => return Some(Found::Failed { path, error }),
        Err(_) => return None,
    };
    let old = match Log::read(file, id.take) {
        Ok(old) => old,
        Err(error) => return Some(Found::Failed { path, error }),
    };
    if is_unused(&old) {
        return Some(Found::Empty(path));
    }
    let not_understood = |why: &str| {
        Some(Found::NotUnderstood {
            path: path.clone(),
            why: why.to_owned(),
        })
    };
    let (Some(identity), Some(state)) = (old.identity, old.state) else {
        return not_understood("a damaged log without its sound file");
    };
    if state.phase == Phase::Acknowledged {
        // The user has since renamed the sound file.
        let _ = storage.remove(old.log.into_file(), &path);
        return None;
    }
    if state.name.is_empty() {
        return not_understood("the sound file of this log is gone");
    }
    let Some(wav) = Wav::new(identity.channels, identity.rate, identity.format) else {
        return not_understood("a log with an unknown format");
    };
    let there = is_there(storage, &folder.join(&state.name), &wav, &state);
    let report = Report {
        path: folder.join(&state.name),
        renamed: state.name != crate::names::final_name(&id.name, 1),
        kept_temporary_name: false,
        frames: state.frames,
        sample_rate: identity.rate,
        started_unix_ms: Some(identity.started),
        ended: state.ended,
        gaps_complete: state.gap_count <= old.gaps.len() as u64,
        gaps: clip(old.gaps, state.frames),
        peak: Some(state.peak),
        non_finite: Some(state.non_finite),
        missing_frames: state.missing,
        final_gap_frames: state.final_gap,
        unproven_bytes: state.unproven,
        log_ok: true,
        log: path,
    };
    Some(if there {
        Found::AlreadyFinished(report)
    } else {
        Found::Moved(report)
    })
}

/// Whether the finished file is where the log says, and as long as it says.
fn is_there<S: Storage>(storage: &S, path: &Path, wav: &Wav, state: &State) -> bool {
    let Ok(mut file) = storage.open_read(path) else {
        return false;
    };
    let (Ok(len), Ok(head)) = (file.len(), read_up_to(&mut file, 0, LONGEST_HEADER)) else {
        return false;
    };
    claimed(wav, &head, len) == Some(state.frames)
}
