//! Many voices play one copy of a sound.

use scriptorium_store::{Handle, Sound, Store};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // At most 64 MiB of samples.
    let store = Store::new(Some(64 << 20));
    let kick = store.get_or_load(&"kick", || {
        let samples = (0..4_800).map(|i| (i as f32 * 0.01).sin()).collect();
        Sound::from_planar(samples, 1, 48_000.0)
    })?;

    let voices: Vec<Handle> = vec![kick; 100];
    let audio = std::thread::spawn(move || {
        let mix = |i: usize| -> f32 {
            let samples = voices.iter().filter_map(|voice| voice.channel(0)?.get(i));
            samples.sum()
        };
        println!("sample 100 of the mix: {}", mix(100));
        // The voices drop here. Nothing is freed on this thread.
    });

    audio.join().expect("the audio thread runs");
    println!("{:?}", store.stats());
    Ok(())
}
