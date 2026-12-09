//! Writes one second of a 440 Hz tone to `tone.wav`.
use scriptorium_codec::{SampleFormat, encode_wav};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rate = 48_000_u32;
    let tone: Vec<f32> = (0..rate)
        .map(|i| {
            let seconds = f64::from(i) / f64::from(rate);
            (0.5 * (std::f64::consts::TAU * 440.0 * seconds).sin()) as f32
        })
        .collect();
    std::fs::write("tone.wav", encode_wav(&[tone], rate, SampleFormat::I16)?)?;
    Ok(())
}
