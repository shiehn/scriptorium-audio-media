//! Everything the two halves share. All of it is atomics.

use crate::place::{Loop, Place};
use crate::ring::{Ring, RingMemory, SampleCell};
use crate::sync::{AtomicBool, AtomicU64, Mutant, Ordering, fence, mutant};
use Ordering::{AcqRel, Acquire, Relaxed, Release};

pub(crate) struct Shared {
    /// With one lane, the second one is empty and never used.
    pub lanes: [Lane; 2],
    pub offer: Offer,
    pub report: Report<WORDS>,
    /// A fault while loading for a waiting reader: `command << 8 | code`.
    pub load_fault: AtomicU64,
    pub reader_gone: AtomicBool,
    pub feeder_gone: AtomicBool,
    /// With one lane: a seek from the feeder, for the reader to adopt at its
    /// next block. The roles of `report` are reversed here: the feeder writes
    /// and the reader reads.
    pub request: Report<REQUEST>,
    /// With one lane: the reader still plays an old place out of the lane,
    /// although its report says that it waits, so the feeder must not reset
    /// the lane. The reader sets it before that report, and clears it with
    /// Release after its last copy from the lane.
    pub holding: AtomicBool,
}

impl Shared {
    /// One lane, as with `Lanes::One`.
    #[cfg(all(loom, test))]
    pub fn one(channels: usize, cap: usize) -> Self {
        Self::with_lanes([Lane::new(channels, cap), Lane::empty()])
    }

    pub fn with_lanes(lanes: [Lane; 2]) -> Self {
        Self {
            lanes,
            offer: Offer::new(),
            report: Report::new(),
            load_fault: AtomicU64::new(0),
            reader_gone: AtomicBool::new(false),
            feeder_gone: AtomicBool::new(false),
            request: Report::new(),
            holding: AtomicBool::new(false),
        }
    }
}

// ---------- Lanes ----------

/// What an offered lane holds. Fixed from the offer until the lane is reused.
#[derive(Clone, Copy)]
pub(crate) struct Card {
    pub plan: Place,
    /// The reader's command number that the lane was loaded for.
    pub cmd: u64,
    /// For a splice: the time in the playing plan at which to switch.
    pub at: u64,
}

/// "No fault frame": a fault lies where loading stopped, at `written`.
pub(crate) const NO_FRAME: u64 = u64::MAX;

/// A ring of samples, indexed by plan time. Only the feeder writes it.
pub(crate) struct Lane {
    cap: usize,
    ring: Ring,
    written: AtomicU64,
    /// A fault code, or 0. The fault lies at `fault_frame` or at `fault_time`,
    /// whichever comes first, or at time `written` if both are `NO_FRAME`.
    pub fault: AtomicU64,
    /// The first bad frame of the file. Only the feeder writes it, and only
    /// ever lowers it until the lane is reset or the fault is cleared.
    fault_frame: AtomicU64,
    /// The first bad plan time of this lane. Only the feeder writes it, and
    /// only ever lowers it until the lane is reset or the fault is cleared.
    fault_time: AtomicU64,
    card: [AtomicU64; 5],
}

impl Lane {
    #[cfg(all(loom, test))]
    pub fn new(channels: usize, cap: usize) -> Self {
        let cells: Box<[SampleCell]> = (0..channels * cap).map(|_| SampleCell::default()).collect();
        Self::with_memory(Box::new(cells), cap)
    }

    /// A lane over memory the app provides, which holds at least
    /// `channels * cap` samples.
    pub fn with_memory(memory: Box<dyn RingMemory>, cap: usize) -> Self {
        Self {
            cap,
            ring: Ring::new(memory, cap),
            written: AtomicU64::new(0),
            fault: AtomicU64::new(0),
            fault_frame: AtomicU64::new(NO_FRAME),
            fault_time: AtomicU64::new(NO_FRAME),
            card: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    /// The unused second lane of a stream with one lane. It holds no samples,
    /// and nothing may index it.
    pub fn empty() -> Self {
        Self::with_memory(Box::new(Box::<[SampleCell]>::default()), 0)
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn index(&self, time: u64) -> usize {
        (time % self.cap as u64) as usize
    }

    /// Feeder: writes samples from `time` on. They count once published.
    pub fn write(&self, channel: usize, time: u64, samples: &[f32]) {
        let index = self.index(time);
        let (first, second) = samples.split_at((self.cap - index).min(samples.len()));
        self.ring.write_run(channel, index, first);
        self.ring.write_run(channel, 0, second);
    }

    /// Feeder: publishes every sample before `time`.
    pub fn publish(&self, time: u64) {
        let order = if mutant(Mutant::RelaxedWritten) {
            Relaxed
        } else {
            Release
        };
        self.written.store(time, order);
    }

    pub fn written(&self) -> u64 {
        self.written.load(Acquire)
    }

    /// Reader: copies samples from slot `index` on, at most one lane length.
    pub fn read(&self, channel: usize, index: usize, out: &mut [f32]) {
        let (first, second) = out.split_at_mut((self.cap - index).min(out.len()));
        self.ring.read_run(channel, index, first);
        self.ring.read_run(channel, 0, second);
    }

    pub fn get(&self, channel: usize, index: usize) -> f32 {
        self.ring.get(channel, index)
    }

    /// Reader: a cache hint for the samples that a read of up to `n` frames
    /// from plan time `time` copies first, on each of the first `channels`
    /// rows, up to the end of each row. Reads nothing back and changes nothing.
    pub fn prefetch(&self, channels: usize, time: u64, n: usize) {
        if self.cap == 0 || n == 0 {
            return; // no samples to hint (the empty second lane)
        }
        let index = self.index(time);
        for channel in 0..channels {
            self.ring.prefetch(channel, index, n);
        }
    }

    /// Feeder: the frames from file frame `frame` on are bad. With `NO_FRAME`,
    /// everything from `written` on is.
    ///
    /// A lower frame replaces a higher one, never the other way. The frame is
    /// stored before the code, which is stored with Release. So a reader that
    /// sees the code also sees the frame.
    pub fn mark_fault(&self, frame: u64, code: u64) {
        if mutant(Mutant::FaultFrameLate) {
            self.fault.store(code, Release);
            self.lower_fault_frame(frame);
            return;
        }
        self.lower_fault_frame(frame);
        self.fault.store(code, Release);
    }

    fn lower_fault_frame(&self, frame: u64) {
        // Only the feeder writes it, so a load and a store are enough.
        if frame < self.fault_frame.load(Relaxed) {
            self.fault_frame.store(frame, Relaxed);
        }
    }

    /// Feeder: everything from plan time `time` on is bad, in this lane's
    /// plan. As with [`mark_fault`](Self::mark_fault), a lower time replaces a
    /// higher one, and the time is stored before the code.
    pub fn mark_fault_time(&self, time: u64, code: u64) {
        if mutant(Mutant::FaultTimeLate) {
            self.fault.store(code, Release);
            self.lower_fault_time(time);
            return;
        }
        self.lower_fault_time(time);
        self.fault.store(code, Release);
    }

    fn lower_fault_time(&self, time: u64) {
        // Only the feeder writes it, so a load and a store are enough.
        if time < self.fault_time.load(Relaxed) {
            self.fault_time.store(time, Relaxed);
        }
    }

    /// Reader: the fault code, or 0, the first bad file frame, or `NO_FRAME`,
    /// and the first bad plan time, or `NO_FRAME`. Load it before `written`,
    /// which is final once a fault is seen.
    pub fn fault_view(&self) -> (u64, u64, u64) {
        let code = self.fault.load(Acquire);
        (
            code,
            self.fault_frame.load(Relaxed),
            self.fault_time.load(Relaxed),
        )
    }

    /// Feeder: forgets the fault, for `retry`.
    pub fn clear_fault(&self) {
        self.fault.store(0, Release);
        self.fault_frame.store(NO_FRAME, Relaxed);
        self.fault_time.store(NO_FRAME, Relaxed);
    }

    /// Feeder: prepares the lane for another plan. The lane must not be
    /// offered or in use. The next offer publishes all of this.
    pub fn reset(&self, card: &Card, written: u64) {
        let (a, b) = Loop::pack(card.plan.looped);
        for (word, v) in self
            .card
            .iter()
            .zip([card.plan.frame, a, b, card.cmd, card.at])
        {
            word.store(v, Relaxed);
        }
        self.fault.store(0, Relaxed);
        self.fault_frame.store(NO_FRAME, Relaxed);
        self.fault_time.store(NO_FRAME, Relaxed);
        self.written.store(written, Relaxed);
    }

    /// Reader: what the lane holds. It can be a mixture if the offer is
    /// withdrawn meanwhile. Taking the offer then fails, so nothing uses it.
    /// `Loop::new` keeps a mixed loop from dividing by zero.
    pub fn card(&self) -> Card {
        let [frame, a, b, cmd, at] = std::array::from_fn(|i| self.card[i].load(Relaxed));
        Card {
            plan: Place {
                frame,
                looped: Loop::new(a, b),
            },
            cmd,
            at,
        }
    }
}

// ---------- The offer ----------

/// Why a lane is offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The place that the reader is waiting for.
    Load = 0,
    /// `Feeder::seek`, with two lanes.
    Jump = 1,
    /// A loop change, with two lanes.
    Splice = 2,
    /// Kept for a later `Reader::seek`, with two lanes.
    Prepared = 3,
}

/// No offer.
pub(crate) const NONE: u64 = 0;

/// Serial numbers start at 1 and never repeat. A token that is still there
/// therefore proves that the same offer was there all along.
pub(crate) fn token(serial: u64, kind: Kind) -> u64 {
    serial << 2 | kind as u64
}

pub(crate) fn kind(token: u64) -> Kind {
    match token & 3 {
        0 => Kind::Load,
        1 => Kind::Jump,
        2 => Kind::Splice,
        _ => Kind::Prepared,
    }
}

/// Hands a lane from the feeder to the reader: the lane the reader is not
/// using, or with one lane, the only one after the reader gave it up.
pub(crate) struct Offer(AtomicU64);

impl Offer {
    pub fn new() -> Self {
        Self(AtomicU64::new(NONE))
    }

    /// Feeder: offers the spare lane. No other offer may be open.
    pub fn put(&self, token: u64) {
        self.0.store(token, Release);
    }

    pub fn peek(&self) -> u64 {
        self.0.load(Acquire)
    }

    /// Reader: takes the lane and gives up the one it used before. Release
    /// puts its last copy from the old lane before any reuse of that lane.
    pub fn take(&self, token: u64) -> bool {
        self.0
            .compare_exchange(token, NONE, AcqRel, Relaxed)
            .is_ok()
    }

    /// Feeder: withdraws the offer. False if the reader took it first.
    pub fn withdraw(&self, token: u64) -> bool {
        if mutant(Mutant::PlainWithdraw) {
            self.0.store(NONE, Release);
            return true;
        }
        self.0
            .compare_exchange(token, NONE, AcqRel, Acquire)
            .is_ok()
    }
}

// ---------- The report ----------

/// A sequence lock made of atomics. One side writes, in a fixed number of
/// steps. The other side loads a whole snapshot, or none.
pub(crate) struct Report<const N: usize> {
    seq: AtomicU64,
    words: [AtomicU64; N],
}

impl<const N: usize> Report<N> {
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            words: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    fn write(&self, change: impl FnOnce(&[AtomicU64; N])) {
        let seq = self.seq.load(Relaxed); // only this side writes it
        self.seq.store(seq + 1, Relaxed);
        if !mutant(Mutant::NoFences) {
            fence(Release);
        }
        change(&self.words);
        self.seq.store(seq + 2, Release);
    }

    pub fn store(&self, values: &[u64; N]) {
        self.write(|words| {
            for (word, v) in words.iter().zip(values) {
                word.store(*v, Relaxed);
            }
        });
    }

    /// Changes one word and leaves the others.
    pub fn store_one(&self, index: usize, value: u64) {
        self.write(|words| {
            if let Some(word) = words.get(index) {
                word.store(value, Relaxed);
            }
        });
    }

    pub fn try_load(&self) -> Option<[u64; N]> {
        let before = self.seq.load(Acquire);
        let values = std::array::from_fn(|i| self.words[i].load(Relaxed));
        if !mutant(Mutant::NoFences) {
            fence(Acquire);
        }
        let after = self.seq.load(Relaxed);
        (before == after && before.is_multiple_of(2)).then_some(values)
    }

    /// A few tries. With `None` the caller keeps its previous snapshot.
    pub fn load(&self) -> Option<[u64; N]> {
        (0..4).find_map(|_| self.try_load())
    }
}

pub(crate) const WORDS: usize = 15;
/// The index of `Words::clock`.
pub(crate) const CLOCK: usize = 14;

/// What the reader reports.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Words {
    /// Counts `seek` and `set_loop` calls, and adopted requests.
    pub cmd: u64,
    /// The command number of the last seek.
    pub seek_no: u64,
    /// The command number of a loop request made since then, or 0.
    pub loop_no: u64,
    pub looped: Option<Loop>,
    /// Counts `prepare` calls.
    pub prep_no: u64,
    pub prep: Place,
    /// Counts lanes taken.
    pub takes: u64,
    pub plan: Place,
    /// The lane in use holds `plan`. False while the reader waits for it.
    pub live: bool,
    pub clock: u64,
}

impl Words {
    pub fn pack(&self) -> [u64; WORDS] {
        let (la, lb) = Loop::pack(self.looped);
        let (pa, pb) = Loop::pack(self.prep.looped);
        let (a, b) = Loop::pack(self.plan.looped);
        [
            self.cmd,
            self.seek_no,
            self.loop_no,
            la,
            lb,
            self.prep_no,
            self.prep.frame,
            pa,
            pb,
            self.takes,
            self.plan.frame,
            a,
            b,
            u64::from(self.live),
            self.clock,
        ]
    }

    pub fn unpack(w: [u64; WORDS]) -> Self {
        let [
            cmd,
            seek_no,
            loop_no,
            la,
            lb,
            prep_no,
            pf,
            pa,
            pb,
            takes,
            f,
            a,
            b,
            live,
            clock,
        ] = w;
        Self {
            cmd,
            seek_no,
            loop_no,
            looped: Loop::new(la, lb),
            prep_no,
            prep: Place {
                frame: pf,
                looped: Loop::new(pa, pb),
            },
            takes,
            plan: Place {
                frame: f,
                looped: Loop::new(a, b),
            },
            live: live != 0,
            clock,
        }
    }
}

// ---------- The request (one lane) ----------

/// The words of a request: `[serial, frame, loop start, loop end]`.
pub(crate) const REQUEST: usize = 4;

/// A seek from the feeder. Serial numbers start at 1, and 0 means "none".
pub(crate) fn pack_request(serial: u64, place: Place) -> [u64; REQUEST] {
    let (a, b) = Loop::pack(place.looped);
    [serial, place.frame, a, b]
}

pub(crate) fn unpack_request(w: [u64; REQUEST]) -> (u64, Place) {
    let [serial, frame, a, b] = w;
    (
        serial,
        Place {
            frame,
            looped: Loop::new(a, b),
        },
    )
}
