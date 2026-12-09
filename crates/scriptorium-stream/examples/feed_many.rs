//! One thread feeds every file named on the command line. Without an audio
//! device, the main thread reads them all at about normal speed.

use scriptorium_stream::{
    Config, DEFAULT_READ_BYTES, Feeder, FileFrames, FsSource, Next, State, next_up, stream,
};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::{error::Error, thread, time::Duration};

type FileFeeder = Feeder<FileFrames<FsSource>>;

/// Runs until the sender and all readers are gone.
fn feed_all(inbox: Receiver<FileFeeder>) {
    let mut all: Vec<FileFeeder> = Vec::new();
    loop {
        loop {
            match inbox.try_recv() {
                Ok(feeder) => all.push(feeder),
                Err(TryRecvError::Disconnected) if all.is_empty() => return,
                Err(_) => break,
            }
        }
        all.retain(|f| !f.reader_gone());
        match next_up(all.iter_mut().map(|f| f.need())) {
            Next::Serve(i) => {
                if let Err(e) = all[i].fill() {
                    eprintln!("stream {i}: {e}");
                }
            }
            Next::Wait(time) => thread::sleep(time),
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let (outbox, inbox) = channel();
    let feeding = thread::spawn(move || feed_all(inbox));
    let mut readers = Vec::new();
    for path in std::env::args().skip(1) {
        let file = FsSource::open(&path)?;
        let source = FileFrames::open(file, 2, DEFAULT_READ_BYTES).map_err(|(_, e)| e)?;
        let (reader, feeder) = stream(source, Config::default())?;
        outbox.send(feeder)?;
        readers.push((path, reader));
    }
    drop(outbox);
    while readers
        .iter()
        .any(|(_, r)| !r.is_ready() && r.state() == State::Loading)
    {
        thread::sleep(Duration::from_millis(1));
    }
    let (mut left, mut right) = ([0.0f32; 480], [0.0f32; 480]);
    while !readers.is_empty() {
        readers.retain_mut(|(path, reader)| {
            let state = reader.read(&mut [&mut left[..], &mut right[..]]).state;
            let done = matches!(state, State::Ended | State::Failed(_));
            if done {
                println!("{path}: {state:?}, {:?}", reader.counters());
            }
            !done
        });
        thread::sleep(Duration::from_millis(10));
    }
    feeding.join().map_err(|_| "the feeder thread panicked")?;
    Ok(())
}
