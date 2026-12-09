![Scriptorium](docs/images/audio-media.png)

# Scriptorium

**Audio files in and out, starting with WAV and AIFF decoding.**

Scriptorium is part of **Signals & Sorcery**, an ecosystem of Rust audio components for building high-performance audio
applications and DAWs.

**Status: early. Decoding works. Everything else is planned.** It is not on crates.io, and the interface may change.

**Documentation:** [signalsandsorcery.com/components/scriptorium-audio-media](https://signalsandsorcery.com/components/scriptorium-audio-media/) · [all twelve components](https://signalsandsorcery.com/components/) · [for agents](https://signalsandsorcery.com/#for-agents) · [llms.txt](https://signalsandsorcery.com/llms.txt)

## Decode a file

```toml
[dependencies]
scriptorium-codec = { git = "https://github.com/shiehn/scriptorium-audio-media" }
```

```rust,no_run
let bytes = std::fs::read("kick.wav")?;
let sound = scriptorium_codec::decode(&bytes, 2)?; // keep at most 2 channels
println!("{} Hz, {} frames", sound.header.format.sample_rate, sound.frames);
let left: &[f32] = sound.channel(0);
# Ok::<(), Box<dyn std::error::Error>>(())
```

From a clone, `cargo run -p scriptorium-codec --example wav_info -- song.wav` describes a file.

`scriptorium-codec` takes bytes and gives samples. It opens no files and starts no threads, so it also works in a web page.
It has no dependencies and no unsafe code. For files too large for memory, use `parse_header` with `DataDecoder`.

## What it reads

| File | Samples |
|---|---|
| WAV, RF64, BW64 | 8, 16, 24 and 32-bit integer; 32 and 64-bit float |
| AIFF | 1 to 32-bit integer |
| AIFF-C | The same, in either byte order; 32 and 64-bit float |

- **1 to 8 channels,** at 1 Hz to 1.536 MHz.
- **Exact:** integers up to 24 bits and 32-bit floats convert without rounding. NaN and infinity become 0 and are counted.
- **Damaged files:** a cut-off file gives the whole frames it still has, with a note in the header. Anything it can't
  understand is refused with a reason.
- **Not supported:** compressed formats such as ADPCM, A-law, μ-law, MP3 and FLAC, and tags or other metadata.

## Tested

- The tests check every 8, 16 and 24-bit WAV sample value.
- A fuzz target checks that no file makes the decoder crash, and that its three ways of decoding agree. With
  [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) and nightly Rust: `cargo +nightly fuzz run decode`.
- Tests pass on macOS (Apple silicon), Linux and Windows (x86-64). It builds for web (wasm32), Android and iOS, but has not
  been run there yet.

**Speed** on an Intel i7-7700 in 512-frame stereo blocks: 2.0 ns per frame for 32-bit float, 2.2 for 16-bit and 3.2 for
24-bit. Stereo integer files can be made faster, and that is on the list.

## Planned

A WAV writer, a shared sample store, streaming from disk and crash-safe recording. No dates yet.

## The Signals & Sorcery components

Signals & Sorcery is an ecosystem of twelve Rust audio components ([signalsandsorcery.com](https://signalsandsorcery.com)). Each one is useful on its own, and together they
make a complete engine for audio applications and DAWs. Components meet at small published interfaces (traits, plain
data types, a wire protocol and documented file formats), never at each other's internals, so any one of them can be
replaced by another crate or by your own code.

| Component | Repository | Role | Status |
|---|---|---|---|
| [Runecraft](https://signalsandsorcery.com/components/runecraft-audio-core/) | [runecraft-audio-core](https://github.com/shiehn/runecraft-audio-core) | Shared contracts, realtime safety, process isolation and realtime-safe logging: the floor every other component stands on | Available (0.4, macOS) |
| [Orrery](https://signalsandsorcery.com/components/orrery-musical-time/) | [orrery-musical-time](https://github.com/shiehn/orrery-musical-time) | Tempo and meter, transports, bar, beat and sample maths, timed MIDI | Available (0.4, macOS) |
| [Summoner](https://signalsandsorcery.com/components/summoner-plugin-host/) | [summoner-plugin-host](https://github.com/shiehn/summoner-plugin-host) | Out-of-process VST3 and Audio Unit plugin hosting with crash isolation | Available (0.4, macOS) |
| [Aethergate](https://signalsandsorcery.com/components/aethergate-audio-platform/) | [aethergate-audio-platform](https://github.com/shiehn/aethergate-audio-platform) | Audio devices (cpal, CoreAudio, a fake device for tests) and shared-memory meters | Planned |
| [Leyline](https://signalsandsorcery.com/components/leyline-audio-graph/) | [leyline-audio-graph](https://github.com/shiehn/leyline-audio-graph) | A realtime audio graph with delay compensation, and a compiler from an edit model to a graph | Planned |
| [Cantrips](https://signalsandsorcery.com/components/cantrips-audio-dsp/) | [cantrips-audio-dsp](https://github.com/shiehn/cantrips-audio-dsp) | Small audio processors over plain buffers, starting with a limiter | Early: the limiter works |
| [Scriptorium](https://signalsandsorcery.com/components/scriptorium-audio-media/) | [scriptorium-audio-media](https://github.com/shiehn/scriptorium-audio-media) | Decode and encode, a sample store, streaming voices, crash-safe recording | Early: WAV and AIFF decoding works |
| [Tapestry](https://signalsandsorcery.com/components/tapestry-session-model/) | [tapestry-session-model](https://github.com/shiehn/tapestry-session-model) | Tracks, clips, lanes and scenes; edits with undo; a crash-safe project store | Planned |
| [Procession](https://signalsandsorcery.com/components/procession-timeline-engine/) | [procession-timeline-engine](https://github.com/shiehn/procession-timeline-engine) | What plays in each block: regions, notes, automation, launches | Planned |
| [Grimoire](https://signalsandsorcery.com/components/grimoire-daw-engine/) | [grimoire-daw-engine](https://github.com/shiehn/grimoire-daw-engine) | The assembled engine and its headless JSON-RPC protocol | Planned |
| [Familiar](https://signalsandsorcery.com/components/familiar-plugin-sdk/) | [familiar-plugin-sdk](https://github.com/shiehn/familiar-plugin-sdk) | An SDK for plugins and panels that extend a Signals & Sorcery engine | Planned |
| [Glyphwork](https://signalsandsorcery.com/components/glyphwork-audio-ui/) | [glyphwork-audio-ui](https://github.com/shiehn/glyphwork-audio-ui) | Audio UI widgets: meters, knobs, faders, waveforms | Planned |

Dependencies point down, never up. A component may depend on components in the rows below it, never on one above
it, and most need far less than everything below them.

```text
Extend and display   Familiar, Glyphwork
The engine           Grimoire
Musical structure    Tapestry, Procession
Signal flow          Leyline
Sound and devices    Cantrips, Scriptorium, Aethergate, Summoner
The floor            Runecraft, Orrery
```

## Licence

MIT. See [LICENSE](LICENSE).
