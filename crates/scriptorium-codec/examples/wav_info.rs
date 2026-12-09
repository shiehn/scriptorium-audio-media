//! Prints what a WAV or AIFF file holds: `cargo run -p scriptorium-codec --example wav_info -- song.wav`

use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::args().nth(1).ok_or("give a WAV or AIFF file")?;
    let sound = scriptorium_codec::decode(&std::fs::read(path)?, 8)?;
    let format = sound.header.format;
    let seconds = sound.frames as f64 / format.sample_rate;
    println!(
        "{:?}, {:?}, {} Hz",
        format.container, format.encoding, format.sample_rate
    );
    println!("{} channels, {seconds:.2} seconds", format.channels);
    for c in 0..sound.channels {
        let peak = sound.channel(c).iter().fold(0.0_f32, |p, x| p.max(x.abs()));
        println!("channel {}: peak {peak:.4}", c + 1);
    }
    Ok(())
}
