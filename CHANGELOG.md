# Changelog

Scriptorium is pre-1.0: a minor release may change the public API. Each such change is listed here.

## 0.3.0

### Added

- `scriptorium-stream`: `Reader::prefetch(frames)`, a cache hint for a mixer that renders many readers in one
  callback. Called on the next reader while the current one renders, it asks for that reader's shared state, and the
  first ring samples of its next `read` of `frames` frames, to be brought into the cache. Measured with 256 mono
  readers at 48 kHz in 128-frame blocks on Windows x86_64, it cut the callback's p99 by about 12 % and its median by
  about 27 %, with the output unchanged.
  - It is only a hint: it changes no state and reads nothing back, so reads are bit-identical whether it is called,
    any number of times, or not.
  - It is realtime-safe: no allocation, lock, system call or panic, and work bounded by `frames`, clamped to a lane.
  - x86_64: `_mm_prefetch` with `_MM_HINT_T0` per 64-byte line. aarch64: `prfm pldl1keep` per line, by inline
    assembly. wasm32 and every other target: nothing.
  - Its `unsafe` lives in `ring.rs`, still the crate's one module with `unsafe` code.
- `scriptorium-stream`: the example `prefetch_bench`, which reports the cost of one `prefetch(128)`.

## 0.2.0

### Added

- `scriptorium-stream`: options to play like another player, in `Config::play`. Fades can be decided once per block
  (`Decide::PerBlock`), a seek can cut instead of crossfading (`Switch::Cut`), one ring can replace two
  (`Lanes::One`, half the memory), and a fault can be reported at an exact frame (`Feeder::fault_at`,
  `StreamError::FaultAt`). The defaults keep the earlier behaviour exactly.
- `scriptorium-stream`: the counters `late_blocks`, `silenced_frames` and `faults`; `Feeder::hold`, `Reader::clock`,
  `is_ready_for` and `try_set_loop`.
- `scriptorium-stream`: `Feeder::fault_at_clock`, a fault at a moment of play rather than at a frame of the file. In a
  loop it stops one pass, where `fault_at` stops every pass that reaches the frame.

### Changed

- **`scriptorium-stream::Config` gained the field `play`.** Code that builds a `Config` with a struct literal must
  add the field or end the literal with `..Config::default()`.
- **`scriptorium-stream::RingMemory` is now an `unsafe trait` over plain `f32` samples.** It was a safe trait
  returning `&[AtomicU32]`; it now returns the first sample (`region() -> NonNull<f32>`) and the count (`len()`).
  - The layout: `channels * frames` samples per lane, channel-major, as `stream_in` asks for them.
  - The contract an implementer takes on: the same aligned pointer every time, valid for reads and writes of
    `len()` samples, used by nothing but the stream, valid until the value drops.
  - An app that brings no memory uses `Box<[SampleCell]>` (new, implements the trait) and writes no `unsafe`.
  - Why: a block is now one copy (`memcpy`) instead of a load per sample, which cuts the render tail (p99) by
    about a third.
    The publish protocol already kept the reader and the feeder on different samples; the crate's one `unsafe`
    module, `ring.rs`, relies on it and states how, and loom checks every sample access against it.
- `scriptorium-stream` is `#![deny(unsafe_code)]` (was `forbid`), with `allow` in `ring.rs` only.
