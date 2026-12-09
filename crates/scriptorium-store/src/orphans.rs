//! Sounds that outlived their store.

use std::sync::Mutex;

use crate::sync::lock;
use crate::table::{Bodies, Table, free};

static ORPHANS: Mutex<Vec<Table>> = Mutex::new(Vec::new());

/// Takes over the table of a dropped store.
pub(crate) fn adopt(mut table: Table) {
    let mut bodies = Bodies::new();
    table.forget_all();
    table.collect_into(&mut bodies);
    if !table.is_empty() {
        lock(&ORPHANS).push(table);
    }
    free(bodies);
}

/// Frees sounds that outlived their store and are no longer held.
/// Returns the bytes freed. Not for the audio thread.
///
/// A plug-in should call this before it unloads, after dropping its stores
/// and handles. Nothing else can free that memory once its code is gone.
pub fn collect_orphans() -> u64 {
    let mut bodies = Bodies::new();
    lock(&ORPHANS).retain_mut(|table| {
        table.collect_into(&mut bodies);
        !table.is_empty()
    });
    free(bodies)
}
