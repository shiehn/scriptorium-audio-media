//! Deliberate mistakes, switched on by tests to prove that the simulated disk
//! catches them. Outside tests `on` is always false and costs nothing.
#![forbid(unsafe_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mutant {
    HeaderBeforeSound,
    TrustSecondFlush,
    TwoPeriodsUnflushed,
    RenameBeforeHeaderFlush,
    NoFolderFlushAtStart,
    NoFolderFlushAtEnd,
    IntentNotFlushed,
    GapsAfterHeader,
    #[allow(dead_code)] // the check exists only where a file can be renamed while it is open
    NoNameCheck,
}

#[cfg(not(test))]
pub(crate) const fn on(_: Mutant) -> bool {
    false
}

#[cfg(test)]
thread_local! {
    static ACTIVE: std::cell::Cell<Option<Mutant>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn on(mutant: Mutant) -> bool {
    ACTIVE.with(|active| active.get() == Some(mutant))
}

/// Runs `body` with one mistake switched on.
#[cfg(all(test, not(loom)))]
pub(crate) fn with<T>(mutant: Mutant, body: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ACTIVE.with(|active| active.set(None));
        }
    }
    ACTIVE.with(|active| active.set(Some(mutant)));
    let _reset = Reset;
    body()
}
