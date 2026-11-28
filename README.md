![Scriptorium](docs/images/audio-media.png)

# Scriptorium

**Decode and encode, a sample store, streaming voices, crash-safe recording.**

Scriptorium is the component that gets audio from files into an engine and from an engine back onto disk, and is
part of **Signals & Sorcery**, an ecosystem of Rust audio components for building high-performance audio applications
and DAWs.

**Status: Planned: no code yet. This repository holds the design.**

**Documentation:** [signalsandsorcery.com/components/scriptorium-audio-media](https://signalsandsorcery.com/components/scriptorium-audio-media/) · [all twelve components](https://signalsandsorcery.com/components/) · [for agents](https://signalsandsorcery.com/#for-agents) · [llms.txt](https://signalsandsorcery.com/llms.txt)

## What it does

Media answers one question: "give me this range of this source, in time". Scriptorium answers it for files of any
size, under a memory budget, without the audio thread ever touching the disk.

- **Codecs.** A `Codec` trait for decoding and encoding. Built in: a small, dependency-free, fuzzed WAV, RF64 and AIFF
  decoder and a WAV and RF64 encoder (16-bit, 24-bit and 32-bit float). Optional adapters for symphonia (more formats)
  and rubato (sample-rate conversion), behind features.
- **A resident sample store.** Short samples are decoded once and kept in memory, shared between every voice that
  plays them, with a memory budget and clear eviction rules.
- **Streaming voices.** Long files are read ahead on a background thread into a ring that a realtime voice reads
  from. A seek is a request, not a wait. An underrun is reported, never hidden.
- **Waveform peaks.** Peak data at several zoom levels, computed off the audio thread, for user interfaces to draw.
- **Crash-safe recording.** A take writer that streams input to disk from a non-realtime thread, with a sidecar
  journal. After a crash or power loss, the take is recovered up to the last journal point and its header is fixed.
  Large takes are promoted to RF64 automatically.
- **Missing media reports.** A source that has gone missing or failed to decode is reported with its reason, so an
  application can show it or offer to relink.

## How it will be used

```rust
// Illustrative sketch: planned, not final.
use scriptorium::{SampleStore, StoreBudget, Stream, TakeWriter, TakeFormat};

// Load short samples into a shared store.
let store = SampleStore::new(StoreBudget::megabytes(512));
let kick = store.load("samples/kick.wav")?;          // decoded once, shared

// Stream a long file into a realtime voice.
let (mut feeder, mut voice) = Stream::open("stems/vocals.wav", 48_000.0)?;
std::thread::spawn(move || feeder.run());             // reads ahead off the audio thread
// audio thread: voice.read(&mut out) never blocks; a miss is counted and reported

// Record a take.
let mut take = TakeWriter::create("takes/take-01.wav", TakeFormat::f32(2, 48_000))?;
take.write_from(&capture_ring)?;                      // on a writer thread
take.finish()?;

// After a crash:
let recovered = scriptorium::recover("takes/take-01.wav")?;
```

## Design principles

- **The audio thread never waits on a disk.** Every read and write happens on a background thread. The realtime side
  only reads and writes rings.
- **Crash safety is tested.** Recording and recovery run against a crash simulator that cuts writes at every step.
- **Untrusted input.** Files come from anywhere. The built-in decoder is fuzzed and refuses what it doesn't
  understand, with a reason.
- **Budgets, not surprises.** Memory and read-ahead are bounded and visible.
- **No global state.** Stores and streams are values you create.
- **Headless.** Peaks are data; drawing them is a user interface's job.
- **Platforms.** macOS, Windows and Linux. A WebAssembly build that decodes into Web Audio buffers is a later
  exploration.

## How it fits

Scriptorium is in the "sound and devices" row of Signals & Sorcery. It depends on
[Runecraft](https://github.com/shiehn/runecraft-audio-core) for rings and thread rules. Above it,
[Leyline](https://github.com/shiehn/leyline-audio-graph)'s players read its voices,
[Procession](https://github.com/shiehn/procession-timeline-engine) decides when a region plays and asks for that
range, [Tapestry](https://github.com/shiehn/tapestry-session-model) refers to media by content, and
[Grimoire](https://github.com/shiehn/grimoire-daw-engine) runs recording and bounces through it.

What Scriptorium deliberately doesn't do:

- **No scheduling.** It never decides when something plays.
- **No device input.** Capturing from hardware is
  [Aethergate](https://github.com/shiehn/aethergate-audio-platform)'s job; Scriptorium writes what it is given.
- **No competing codecs.** Beyond the small built-in formats, it adapts existing crates.
- **No time-stretch of its own.** A specialist crate can plug in for that later, with cached renders kept here.

## The Signals & Sorcery components

Signals & Sorcery is an ecosystem of twelve Rust audio components ([signalsandsorcery.com](https://signalsandsorcery.com)). Each one is useful on its own, and together they
make a complete engine for audio applications and DAWs. Components meet at small published interfaces (traits, plain
data types, a wire protocol and documented file formats), never at each other's internals, so any one of them can be
replaced by another crate or by your own code.

| Component | Repository | Role | Status |
|---|---|---|---|
| [Runecraft](https://signalsandsorcery.com/components/runecraft-audio-core/) | [runecraft-audio-core](https://github.com/shiehn/runecraft-audio-core) | Shared contracts, realtime safety, process isolation and realtime-safe logging: the floor every other component stands on | Available (0.2, macOS) |
| [Orrery](https://signalsandsorcery.com/components/orrery-musical-time/) | [orrery-musical-time](https://github.com/shiehn/orrery-musical-time) | Tempo and meter, transports, bar, beat and sample maths, timed MIDI | Available (0.2, macOS) |
| [Summoner](https://signalsandsorcery.com/components/summoner-plugin-host/) | [summoner-plugin-host](https://github.com/shiehn/summoner-plugin-host) | Out-of-process VST3 and Audio Unit plugin hosting with crash isolation | Available (0.2, macOS) |
| [Aethergate](https://signalsandsorcery.com/components/aethergate-audio-platform/) | [aethergate-audio-platform](https://github.com/shiehn/aethergate-audio-platform) | Audio devices (cpal, CoreAudio, a fake device for tests) and shared-memory meters | Planned |
| [Leyline](https://signalsandsorcery.com/components/leyline-audio-graph/) | [leyline-audio-graph](https://github.com/shiehn/leyline-audio-graph) | A realtime audio graph with delay compensation, and a compiler from an edit model to a graph | Planned |
| [Cantrips](https://signalsandsorcery.com/components/cantrips-audio-dsp/) | [cantrips-audio-dsp](https://github.com/shiehn/cantrips-audio-dsp) | Built-in mixer DSP: sampler, fader, pan, meters, compressor | Planned |
| [Scriptorium](https://signalsandsorcery.com/components/scriptorium-audio-media/) | [scriptorium-audio-media](https://github.com/shiehn/scriptorium-audio-media) | Decode and encode, a sample store, streaming voices, crash-safe recording | Planned |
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
