//! Whole takes on the simulated disk, stopped at every operation.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::mutant::{Mutant, with};
use crate::sim::Sim;
use crate::wav::{self, Wav};
use crate::{
    Ended, Found, Gap, GapCause, Monitor, Origin, Report, StartError, Step, Storage, TakeFormat,
    TakeOptions, Writer, discard_empty, recover, start,
};

const RATE: u32 = 1000;
const ORIGIN: Origin = Origin(*b"simulated-origin");
const BLOCK: usize = 50;
/// With `at_risk` at half a second.
const PERIOD: u64 = 150;
const LOST: u64 = 30;
/// Given but not yet seen by the writer: one gap and one block.
const IN_HAND: u64 = LOST + BLOCK as u64;
const AFTER_KILL: u64 = PERIOD + IN_HAND;
const AFTER_POWER_CUT: u64 = 2 * PERIOD + IN_HAND;

fn folder() -> &'static Path {
    Path::new("/takes")
}

fn existing() -> PathBuf {
    folder().join("Song.wav")
}

#[derive(Clone, Copy)]
struct Script {
    channels: u16,
    format: TakeFormat,
    /// Lengths of the pushed blocks.
    blocks: &'static [usize],
    /// A gap before the block with this number.
    gap_before: Option<usize>,
}

/// Five periods and a bit, an odd number of bytes, and a gap in the second.
const WHOLE: Script = Script {
    channels: 1,
    format: TakeFormat::I24,
    blocks: &[
        50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 47,
    ],
    gap_before: Some(4),
};

const SHORT: Script = Script {
    channels: 1,
    format: TakeFormat::I24,
    blocks: &[50, 50, 50, 50, 5],
    gap_before: None,
};

fn sample(frame: u64, channel: usize) -> f32 {
    ((frame * 37 + channel as u64 * 11) % 200) as f32 / 256.0 - 0.3
}

impl Script {
    fn options(&self) -> TakeOptions {
        let mut options = TakeOptions::new(folder(), "Song", ORIGIN, self.channels, RATE);
        options.format = self.format;
        options.max_block = 512;
        options.buffer = Duration::from_secs(1);
        options.at_risk = Duration::from_millis(500);
        options.started_unix_ms = 1234;
        options
    }

    fn wav(&self) -> Wav {
        Wav::new(self.channels, RATE, self.format).expect("a valid shape")
    }

    fn gap(&self) -> Option<Gap> {
        self.gap_before.map(|n| Gap {
            at: self.blocks[..n].iter().sum::<usize>() as u64,
            frames: LOST,
            cause: GapCause::Device,
        })
    }

    fn frames(&self) -> u64 {
        self.blocks.iter().sum::<usize>() as u64 + self.gap().map_or(0, |g| g.frames)
    }

    fn block(&self, from: u64, len: usize) -> Vec<Vec<f32>> {
        (0..usize::from(self.channels))
            .map(|c| (from..from + len as u64).map(|i| sample(i, c)).collect())
            .collect()
    }

    /// The encoded sound of the whole take.
    fn sound(&self) -> Vec<u8> {
        let mut all = self.block(0, self.frames() as usize);
        if let Some(gap) = self.gap() {
            for channel in &mut all {
                channel[gap.at as usize..(gap.at + gap.frames) as usize].fill(0.0);
            }
        }
        let mut wav = self.wav();
        let mut out = vec![0; all[0].len() * wav.frame];
        let view: Vec<&[f32]> = all.iter().map(Vec::as_slice).collect();
        wav.encode(&view, &mut out).expect("encode");
        out
    }

    /// Checks a file bit for bit and returns its length in frames.
    fn check(&self, file: &[u8], sound: &[u8]) -> Result<u64, String> {
        let wav = self.wav();
        let claim = wav::parse(file).ok_or("unreadable header")?;
        if !file.starts_with(&wav.header(claim.frames)) {
            return Err("wrong header".into());
        }
        if (file.len() as u64) < wav.end(claim.frames) {
            return Err("the header claims more than the file holds".into());
        }
        let from = wav.header_len as usize;
        let len = claim.frames as usize * wav.frame;
        if sound.get(..len) != Some(&file[from..from + len]) {
            return Err(format!("wrong sound within {} frames", claim.frames));
        }
        Ok(claim.frames)
    }
}

struct Run {
    started: bool,
    /// Frames given to the tap before the machine stopped.
    given: u64,
    report: Option<Report>,
    monitor: Option<Monitor>,
}

/// Polls until there is nothing to do.
fn pump(writer: &mut Writer<Sim>) -> Step {
    loop {
        match writer.poll() {
            Step::Busy | Step::Stopping(_) => {}
            step => return step,
        }
    }
}

fn play(sim: &Sim, script: &Script, after_start: impl FnOnce(&Sim)) -> Run {
    let mut run = Run {
        started: false,
        given: 0,
        report: None,
        monitor: None,
    };
    let Ok((mut tap, mut writer)) = start(sim.clone(), &script.options()) else {
        return run;
    };
    run.started = true;
    run.monitor = Some(writer.monitor());
    after_start(sim);
    for (n, len) in script.blocks.iter().enumerate() {
        if script.gap_before == Some(n) {
            tap.lost(LOST);
            run.given += LOST;
        }
        let _ = tap.push(&script.block(run.given, *len));
        run.given += *len as u64;
        match pump(&mut writer) {
            Step::Idle => {}
            Step::Finished(report) => {
                run.report = Some(report);
                return run;
            }
            _ => return run,
        }
    }
    tap.end(Ended::Normal);
    if let Step::Finished(report) = pump(&mut writer) {
        run.report = Some(report);
    }
    run
}

fn new_disk() -> Sim {
    let sim = Sim::default();
    sim.put_hidden(&existing(), b"KEEP");
    sim
}

fn with_ending(sim: &Sim, ending: &str) -> Vec<PathBuf> {
    sim.paths()
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == ending) && *p != existing())
        .collect()
}

struct Judge<'a> {
    script: &'a Script,
    sound: &'a [u8],
    /// Frames that may be missing.
    slack: u64,
    /// The log is whole, so a report with every gap is due.
    report_due: bool,
}

impl Judge<'_> {
    /// Recovers, then checks everything that was promised.
    fn verify(&self, sim: &Sim, run: &Run) -> Result<(), String> {
        let found = recover(sim, folder(), ORIGIN).map_err(|e| e.to_string())?;
        if sim.bytes(&existing()).as_deref() != Some(b"KEEP") {
            return Err("an existing file was replaced".into());
        }
        if !run.started {
            return Ok(());
        }
        let least = match &run.report {
            Some(report) => report.frames,
            None => run.given.saturating_sub(self.slack),
        };
        let files = with_ending(sim, "wav");
        let [file] = files.as_slice() else {
            let empty = matches!(found.as_slice(), [Found::Empty(_)]);
            return if files.is_empty() && least == 0 && empty {
                Ok(())
            } else {
                Err(format!("{} files; recovery said {found:?}", files.len()))
            };
        };
        if !with_ending(sim, "wavpart").is_empty() {
            return Err("a temporary file is left".into());
        }
        let frames = self
            .script
            .check(&sim.bytes(file).unwrap_or_default(), self.sound)?;
        if frames < least {
            return Err(format!("{frames} frames, but {least} were promised"));
        }
        if !self.report_due {
            return Ok(());
        }
        let report = found.iter().find_map(|f| match f {
            Found::Recovered(r) | Found::AlreadyFinished(r) => Some(r),
            _ => None,
        });
        let report = report.ok_or_else(|| format!("no report: {found:?}"))?;
        let gaps: Vec<Gap> = self
            .script
            .gap()
            .into_iter()
            .filter(|g| g.at < frames)
            .map(|g| Gap {
                frames: g.frames.min(frames - g.at),
                ..g
            })
            .collect();
        if report.frames != frames || report.gaps != gaps || report.path != *file {
            return Err(format!("wrong report for {frames} frames: {report:?}"));
        }
        Ok(())
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

/// Disks after a power cut, and whether a write was cut in half.
fn cuts(sim: &Sim, random: &mut Random) -> Vec<(Sim, bool)> {
    let pending = sim.pending();
    let n = pending.len();
    let mut worlds = Vec::new();
    if n <= 5 {
        for mask in 0..1_u32 << n {
            worlds.push((
                sim.cut(|i| (mask >> i & 1 == 1).then_some(usize::MAX)),
                false,
            ));
        }
    } else {
        worlds.push((sim.cut(|_| None), false));
        worlds.push((sim.cut(|_| Some(usize::MAX)), false));
        for _ in 0..24 {
            worlds.push((
                sim.cut(|_| (random.below(2) == 1).then_some(usize::MAX)),
                false,
            ));
        }
    }
    for (torn, len) in pending.iter().copied().enumerate().filter(|(_, l)| *l > 1) {
        for part in [1, len / 2, len - 1, 1 + random.below(len - 1)] {
            let world = sim.cut(|i| {
                if i == torn {
                    Some(part)
                } else {
                    (random.below(4) > 0).then_some(usize::MAX)
                }
            });
            worlds.push((world, true));
        }
    }
    worlds
}

/// Stops a take at every operation, in every way.
fn sweep(script: &Script, setup: &dyn Fn() -> Sim) -> Result<(), String> {
    let sound = script.sound();
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let whole = setup();
    play(&whole, script, |_| ());
    let judge = |slack| Judge {
        script,
        sound: &sound,
        slack,
        report_due: true,
    };
    for stop in 1..=whole.ops() + 1 {
        let sim = setup();
        sim.stop_at(stop);
        let run = play(&sim, script, |_| ());
        let place = |what: &str, e: String| format!("stopped at {stop}, {what}: {e}");
        judge(AFTER_KILL)
            .verify(&sim.killed(), &run)
            .map_err(|e| place("killed", e))?;
        for (world, torn) in cuts(&sim, &mut random) {
            if let Some(report) = &run.report
                && world.bytes(&report.path).is_none()
            {
                return Err(place("power cut", "the final name is lost".into()));
            }
            // Playable even before recovery, if sectors are written whole.
            if run.started && !torn {
                for part in with_ending(&world, "wavpart") {
                    script
                        .check(&world.bytes(&part).unwrap_or_default(), &sound)
                        .map_err(|e| place("before recovery", e))?;
                }
                // The same without the log.
                let bare = world.copy();
                for log in with_ending(&bare, "wavlog") {
                    bare.delete(&log);
                }
                if !with_ending(&bare, "wavpart").is_empty() {
                    let mut judge = judge(AFTER_POWER_CUT);
                    judge.report_due = false;
                    judge
                        .verify(&bare, &run)
                        .map_err(|e| place("without its log", e))?;
                }
            }
            judge(AFTER_POWER_CUT)
                .verify(&world, &run)
                .map_err(|e| place("power cut", e))?;
        }
    }
    Ok(())
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_take_survives_a_stop_at_every_operation() {
    sweep(&WHOLE, &new_disk).unwrap();
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_full_disk_survives_a_stop_at_every_operation() {
    let empty = new_disk();
    let base = {
        let _take = start(empty.clone(), &SHORT.options()).expect("start");
        empty.used()
    };
    for room in [100, 451, 500] {
        sweep(&SHORT, &|| {
            let sim = new_disk();
            sim.set_capacity(base + room);
            sim
        })
        .unwrap_or_else(|e| panic!("{room} bytes of room: {e}"));
    }
}

#[test]
#[cfg_attr(miri, ignore)]
fn recovery_survives_a_stop_at_every_operation() {
    let sound = WHOLE.sound();
    let judge = Judge {
        script: &WHOLE,
        sound: &sound,
        slack: AFTER_POWER_CUT,
        report_due: true,
    };
    let mut random = Random(77);
    let whole = new_disk();
    play(&whole, &WHOLE, |_| ());
    for stop in 1..=whole.ops() {
        let sim = new_disk();
        sim.stop_at(stop);
        let run = play(&sim, &WHOLE, |_| ());
        for (world, _) in cuts(&sim, &mut random).into_iter().step_by(5) {
            for again in 1.. {
                let second = world.copy();
                second.stop_at(again);
                let _ = recover(&second, folder(), ORIGIN);
                if !second.dead() {
                    break;
                }
                let mut worlds = vec![second.killed()];
                worlds.extend(cuts(&second, &mut random).into_iter().map(|(w, _)| w));
                for third in worlds {
                    judge
                        .verify(&third, &run)
                        .unwrap_or_else(|e| panic!("stops {stop} and {again}: {e}"));
                }
            }
        }
    }
}

/// Every flush fails once, loses its data, and later claims success.
fn failed_flushes() -> Result<(), String> {
    let sound = WHOLE.sound();
    let whole = new_disk();
    play(&whole, &WHOLE, |_| ());
    for number in 1..=whole.flushes() {
        let sim = new_disk();
        sim.fail_flush(number);
        let run = play(&sim, &WHOLE, |_| ());
        if run.started && run.report.is_none() {
            return Err(format!("flush {number}: not finished"));
        }
        let judge = Judge {
            script: &WHOLE,
            sound: &sound,
            slack: 0,
            report_due: false,
        };
        judge
            .verify(&sim.cut(|_| None), &run)
            .map_err(|e| format!("flush {number}: {e}"))?;
    }
    Ok(())
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_failed_flush_is_not_trusted() {
    failed_flushes().unwrap();
    assert!(with(Mutant::TrustSecondFlush, failed_flushes).is_err());
}

#[test]
#[cfg_attr(miri, ignore)]
fn every_ordering_mutant_is_caught() {
    for mutant in [
        Mutant::HeaderBeforeSound,
        Mutant::TwoPeriodsUnflushed,
        Mutant::RenameBeforeHeaderFlush,
        Mutant::NoFolderFlushAtStart,
        Mutant::NoFolderFlushAtEnd,
        Mutant::IntentNotFlushed,
        Mutant::GapsAfterHeader,
    ] {
        let result = with(mutant, || sweep(&WHOLE, &new_disk));
        assert!(result.is_err(), "{mutant:?} was not caught");
    }
    let replacing = sweep(&WHOLE, &|| {
        let sim = new_disk();
        sim.replacing();
        sim
    });
    assert!(replacing.is_err(), "a replacing rename was not caught");
}

#[test]
#[cfg_attr(miri, ignore)]
fn the_disk_is_full_at_every_byte() {
    for format in [TakeFormat::I16, TakeFormat::I24, TakeFormat::F32] {
        for channels in 1..=8 {
            let script = Script {
                channels,
                format,
                ..SHORT
            };
            let sound = script.sound();
            let wav = script.wav();
            let empty = new_disk();
            let base = {
                let _take = start(empty.clone(), &script.options()).expect("start");
                empty.used()
            };
            let need = sound.len() + usize::from(sound.len() % 2 == 1);
            let step = if channels <= 2 { 1 } else { 13 };
            for room in (0..=need).step_by(step) {
                for block_log in [false, true] {
                    let sim = new_disk();
                    sim.set_capacity(base + room);
                    let run = play(&sim, &script, |sim| {
                        if block_log {
                            sim.block_log();
                        }
                    });
                    let place = format!("{format:?}, {channels} channels, {room} bytes");
                    let report = run.report.expect(&place);
                    let file = sim.bytes(&report.path).expect(&place);
                    let frames = script.check(&file, &sound).expect(&place);
                    // One frame may go to make room for the closing byte.
                    let fits = ((room / wav.frame) as u64).min(script.frames());
                    assert!(frames + 1 >= fits && frames <= fits, "{place}: {frames}");
                    assert_eq!(frames, report.frames, "{place}");
                    assert_eq!(file.len() as u64, wav.end(frames), "{place}");
                    assert_eq!(report.log_ok, !block_log, "{place}");
                    let status = run.monitor.expect(&place).status();
                    assert_eq!(status.safe_frames, frames, "{place}");
                    if frames < script.frames() {
                        assert_eq!(report.ended, Ended::DiskFull, "{place}");
                        assert!(report.missing_frames > 0, "{place}");
                    } else {
                        assert_eq!(report.ended, Ended::Normal, "{place}");
                    }
                }
            }
        }
    }
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_damaged_log_does_not_cost_sound() {
    let sound = WHOLE.sound();
    let whole = new_disk();
    play(&whole, &WHOLE, |_| ());
    let sim = new_disk();
    sim.stop_at(whole.ops() / 2);
    let run = play(&sim, &WHOLE, |_| ());
    let world = sim.killed();
    let logs = with_ending(&world, "wavlog");
    let judge = Judge {
        script: &WHOLE,
        sound: &sound,
        slack: AFTER_KILL,
        report_due: false,
    };
    // The identity, both state slots and the first gaps.
    let records = (0..512).chain(4096..4608).chain(8192..8704);
    for at in records.chain(12_288..12_352) {
        let copy = world.copy();
        copy.edit(&logs[0], |bytes| bytes[at] ^= 0xFF);
        judge
            .verify(&copy, &run)
            .unwrap_or_else(|e| panic!("log byte {at}: {e}"));
    }
}

#[test]
fn a_live_take_is_left_alone_and_an_abandoned_one_is_finished() {
    let sim = new_disk();
    let (mut tap, mut writer) = start(sim.clone(), &SHORT.options()).expect("start");
    let _ = tap.push(&SHORT.block(0, 200));
    assert!(matches!(pump(&mut writer), Step::Idle));
    let found = recover(&sim, folder(), ORIGIN).expect("recover");
    assert!(matches!(found.as_slice(), [Found::InUse(_)]), "{found:?}");
    let part = with_ending(&sim, "wavpart").remove(0);
    assert!(discard_empty(&sim, &part).is_err());

    drop(writer);
    assert!(discard_empty(&sim, &part).is_err(), "it holds sound");
    let other = recover(&sim, folder(), Origin([9; 16])).expect("recover");
    assert!(
        matches!(other.as_slice(), [Found::NeedsConfirmation { .. }]),
        "{other:?}"
    );
    let found = recover(&sim, folder(), ORIGIN).expect("recover");
    let [Found::Recovered(report)] = found.as_slice() else {
        panic!("{found:?}");
    };
    assert_eq!((report.frames, report.ended), (150, Ended::Interrupted));
    assert_eq!(report.started_unix_ms, Some(1234));
    report.acknowledge(&sim).expect("acknowledge");
    assert!(recover(&sim, folder(), ORIGIN).expect("recover").is_empty());
}

#[test]
fn an_empty_leftover_can_be_removed() {
    let sim = new_disk();
    drop(start(sim.clone(), &SHORT.options()).expect("start"));
    let found = recover(&sim, folder(), ORIGIN).expect("recover");
    let [Found::Empty(path)] = found.as_slice() else {
        panic!("{found:?}");
    };
    discard_empty(&sim, path).expect("discard");
    assert_eq!(sim.paths(), [existing()]);
}

#[test]
fn a_free_name_is_chosen() {
    let sim = new_disk();
    drop(sim.create(&folder().join("Song (2).wav")).expect("create"));
    let report = play(&sim, &SHORT, |_| ()).report.expect("finished");
    assert_eq!(report.path, folder().join("Song (3).wav"));
    assert!(report.renamed);
}

#[test]
fn a_gap_of_more_than_a_minute_ends_the_take() {
    let sim = new_disk();
    let (mut tap, mut writer) = start(sim, &SHORT.options()).expect("start");
    let _ = tap.push(&SHORT.block(0, 50));
    tap.lost(60 * u64::from(RATE) + 1);
    assert_eq!(tap.push(&SHORT.block(0, 50)), crate::Pushed::Closed);
    let Step::Finished(report) = pump(&mut writer) else {
        panic!("not finished");
    };
    assert_eq!((report.frames, report.ended), (50, Ended::GapTooLong));
    assert_eq!(report.final_gap_frames, 60_001);
}

#[test]
fn a_monitor_can_end_the_take() {
    let sim = new_disk();
    let (mut tap, mut writer) = start(sim, &SHORT.options()).expect("start");
    let _ = tap.push(&SHORT.block(0, 50));
    tap.lost(7);
    writer.monitor().stop(Ended::DeviceLost);
    let Step::Finished(report) = pump(&mut writer) else {
        panic!("not finished");
    };
    assert_eq!((report.frames, report.ended), (57, Ended::DeviceLost));
    assert_eq!(tap.push(&SHORT.block(0, 50)), crate::Pushed::Closed);
}

#[test]
fn bad_options_are_named() {
    let mut options = SHORT.options();
    options.name = "a/b".into();
    let result = start(new_disk(), &options);
    assert!(matches!(result, Err(StartError::InvalidOption("name"))));
}
