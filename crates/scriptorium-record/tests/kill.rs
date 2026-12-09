//! Real processes, killed while recording, and recoveries that race.
#![cfg(not(target_family = "wasm"))]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use scriptorium_record::{
    Disk, Ended, Found, Origin, Report, Step, TakeFormat, TakeOptions, recover, start,
};

const ORIGIN: Origin = Origin(*b"kill-test-origin");
const FOLDER: &str = "SCRIPTORIUM_KILL_TEST";

fn sample(frame: usize) -> f32 {
    (frame % 1000) as f32 / 1000.0
}

fn options(folder: &Path) -> TakeOptions {
    let mut options = TakeOptions::new(folder, "Take", ORIGIN, 1, 48_000);
    options.format = TakeFormat::F32;
    options.at_risk = Duration::from_millis(500);
    options
}

fn new_folder(name: &str) -> PathBuf {
    let name = format!("scriptorium-{}-{name}", std::process::id());
    let folder = std::env::temp_dir().join(name);
    fs::create_dir_all(&folder).expect("a temporary folder");
    folder
}

fn block(from: usize) -> Vec<f32> {
    (from..from + 480).map(sample).collect()
}

/// Compares the file's sound with what was played.
fn check(report: &Report) {
    let bytes = fs::read(&report.path).expect("the finished file");
    let data = bytes
        .windows(4)
        .position(|w| w == b"data")
        .expect("a data chunk");
    let (samples, _) = bytes[data + 8..].as_chunks::<4>();
    assert!(samples.len() as u64 >= report.frames);
    for (i, bytes) in samples.iter().take(report.frames as usize).enumerate() {
        assert_eq!(f32::from_le_bytes(*bytes), sample(i), "frame {i}");
    }
}

/// Not a test of its own: the process that gets killed.
#[test]
fn child() {
    let Some(folder) = std::env::var_os(FOLDER) else {
        return;
    };
    let (mut tap, mut writer) = start(Disk, &options(Path::new(&folder))).expect("start");
    let monitor = writer.monitor();
    println!();
    for n in 0..50_000 {
        let _ = tap.push(&[block(n * 480)]);
        while matches!(writer.poll(), Step::Busy) {}
        println!("safe {}", monitor.status().safe_frames);
        let _ = std::io::stdout().flush();
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_killed_recorder_loses_nothing_it_called_safe() {
    for round in 0..12 {
        let folder = new_folder(&format!("kill-{round}"));
        let mut process = Command::new(std::env::current_exe().expect("this test"))
            .args(["--exact", "child", "--nocapture"])
            .env(FOLDER, &folder)
            .stdout(Stdio::piped())
            .spawn()
            .expect("a child process");
        let output = BufReader::new(process.stdout.take().expect("its output"));
        let mut lines = output.lines().map_while(Result::ok).filter_map(|line| {
            let number = line.strip_prefix("safe ")?;
            number.parse::<u64>().ok()
        });
        let mut safe = lines.nth(40 + round * 17).expect("the child recorded");
        let found = recover(&Disk, &folder, ORIGIN).expect("recover");
        assert!(matches!(found.as_slice(), [Found::InUse(_)]), "{found:?}");

        process.kill().expect("kill");
        process.wait().expect("wait");
        safe = lines.last().unwrap_or(safe);
        let found = recover(&Disk, &folder, ORIGIN).expect("recover");
        let [Found::Recovered(report)] = found.as_slice() else {
            panic!("{found:?}");
        };
        assert!(report.frames >= safe, "{} < {safe}", report.frames);
        assert_eq!(report.ended, Ended::Interrupted);
        check(report);
        let _ = fs::remove_dir_all(folder);
    }
}

#[test]
fn recovery_beside_a_live_recorder_never_touches_it() {
    let folder = new_folder("live");
    let (mut tap, mut writer) = start(Disk, &options(&folder)).expect("start");
    let other = {
        let folder = folder.clone();
        thread::spawn(move || {
            for _ in 0..300 {
                for found in recover(&Disk, &folder, ORIGIN).expect("recover") {
                    assert!(matches!(found, Found::InUse(_)), "{found:?}");
                }
            }
        })
    };
    let mut frames = 0;
    while !other.is_finished() {
        let _ = tap.push(&[block(frames)]);
        frames += 480;
        while matches!(writer.poll(), Step::Busy) {}
    }
    other.join().expect("only live takes were seen");
    tap.end(Ended::Normal);
    let report = loop {
        match writer.poll() {
            Step::Finished(report) => break report,
            Step::Unfinished(error) => panic!("{error}"),
            _ => {}
        }
    };
    assert_eq!(report.frames, frames as u64);
    check(&report);
    let _ = fs::remove_dir_all(folder);
}

#[test]
fn racing_recoveries_finish_a_take_once() {
    for round in 0..30 {
        let folder = new_folder(&format!("race-{round}"));
        let (mut tap, mut writer) = start(Disk, &options(&folder)).expect("start");
        for n in 0..100 {
            let _ = tap.push(&[block(n * 480)]);
        }
        while matches!(writer.poll(), Step::Busy) {}
        drop(writer);

        let racers: Vec<_> = (0..4)
            .map(|_| {
                let folder = folder.clone();
                thread::spawn(move || recover(&Disk, &folder, ORIGIN).expect("recover"))
            })
            .collect();
        let recovered = racers
            .into_iter()
            .flat_map(|racer| racer.join().expect("no panic"))
            .filter(|found| matches!(found, Found::Recovered(_)))
            .count();
        assert_eq!(recovered, 1);
        let files = fs::read_dir(&folder)
            .expect("list")
            .filter_map(Result::ok)
            .filter(|file| file.path().extension().is_some_and(|e| e == "wav"))
            .count();
        assert_eq!(files, 1);
        let _ = fs::remove_dir_all(folder);
    }
}
