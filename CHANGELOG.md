# Changelog

Scriptorium is pre-1.0: a minor release may change the public API. Each such change is listed here.

## Unreleased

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
