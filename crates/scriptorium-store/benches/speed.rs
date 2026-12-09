//! `cargo bench`. Targets, on a 2017 Intel desktop: `get` under 200 ns with
//! 10,000 sounds, and a clone and drop under 20 ns together.

use std::hint::black_box;
use std::time::Instant;

use scriptorium_store::{Handle, Sound, Store};

fn sound() -> Sound {
    Sound::from_planar(vec![0.0; 64], 1, 48_000.0).expect("a valid sound")
}

fn put(store: &Store<u32>, key: u32) -> Handle {
    store.insert(key, sound()).expect("room").into_handle()
}

fn time(name: &str, rounds: u32, mut work: impl FnMut(u32)) {
    for round in 0..rounds / 10 {
        work(round);
    }
    let start = Instant::now();
    for round in 0..rounds {
        work(round);
    }
    let each = start.elapsed().as_nanos() as f64 / f64::from(rounds);
    println!("{name:<40} {each:>8.1} ns");
}

fn main() {
    const SOUNDS: u32 = 10_000;
    let store = Store::new(None);
    let held: Vec<Handle> = (0..SOUNDS).map(|key| put(&store, key)).collect();
    let key = |round: u32| round.wrapping_mul(7_919) % SOUNDS;

    time("clone and drop", 10_000_000, |_| {
        drop(black_box(held[0].clone()));
    });
    time("get and drop, held sound", 2_000_000, |round| {
        drop(black_box(store.get(&key(round))));
    });
    drop(held);
    time("get and drop, unheld sound", 2_000_000, |round| {
        drop(black_box(store.get(&key(round))));
    });

    // These two should be close: held sounds must not slow down dropping.
    for count in [10, SOUNDS] {
        let store = Store::new(Some(u64::from(count + 1) * sound().bytes()));
        let _held: Vec<Handle> = (0..count).map(|key| put(&store, key)).collect();
        let mut next = count;
        time(
            &format!("replace one unused, {count} held"),
            200_000,
            |_| {
                drop(put(&store, next));
                next += 1;
            },
        );
    }
}
