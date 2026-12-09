//! Everything that needs only one thread.

use std::cell::Cell;
use std::convert::Infallible;

use scriptorium_store::{Handle, Inserted, LoadError, MAX_RATE, NoRoom, Sound, SoundError, Store};

/// A mono sound of `frames` samples, so `4 * frames` bytes.
fn sound(value: f32, frames: usize) -> Sound {
    Sound::from_planar(vec![value; frames], 1, 48_000.0).unwrap()
}

fn put(store: &Store<String>, key: &str) -> Handle {
    store
        .insert(key.to_owned(), sound(1.0, 1))
        .unwrap()
        .into_handle()
}

fn first(handle: &Handle) -> f32 {
    handle.channel(0).unwrap()[0]
}

#[test]
fn types_are_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<Handle>();
    check::<Store<String>>();
}

#[test]
fn sounds_are_planar_and_checked() {
    let stereo = Sound::from_planar(vec![1.0, 2.0, 3.0, 4.0], 2, 22_254.545).unwrap();
    assert_eq!(stereo.channel(0), Some(&[1.0, 2.0][..]));
    assert_eq!(stereo.channel(1), Some(&[3.0, 4.0][..]));
    assert_eq!(stereo.channel(2), None);
    assert_eq!(stereo.channel(usize::MAX), None);
    assert_eq!((stereo.channel_count(), stereo.frames()), (2, 2));
    assert_eq!((stereo.rate(), stereo.bytes()), (22_254.545, 16));

    let copied = Sound::from_channels(&[&[1.0, 2.0], &[3.0, 4.0]], 1.0).unwrap();
    assert_eq!(copied.channel(1), Some(&[3.0, 4.0][..]));

    let planar = |len, channels, rate| {
        Sound::from_planar(vec![0.0; len], channels, rate).map(|sound| sound.frames())
    };
    assert_eq!(planar(8, 8, MAX_RATE), Ok(1));
    assert_eq!(planar(0, 1, 1.0), Ok(0));
    assert_eq!(planar(0, 0, 1.0), Err(SoundError::Channels(0)));
    assert_eq!(planar(9, 9, 1.0), Err(SoundError::Channels(9)));
    assert_eq!(planar(3, 2, 1.0), Err(SoundError::UnequalLengths));
    assert_eq!(planar(1, 1, 0.5), Err(SoundError::Rate(0.5)));
    assert!(matches!(
        planar(1, 1, f64::NAN),
        Err(SoundError::Rate(rate)) if rate.is_nan()
    ));
    let unequal = Sound::from_channels(&[&[1.0], &[]], 1.0);
    assert!(matches!(unequal, Err(SoundError::UnequalLengths)));
}

#[test]
fn an_empty_sound_is_stored_even_when_full() {
    let store = Store::new(Some(4));
    let _held = store.insert("full", sound(1.0, 1)).unwrap();
    let empty = store.insert("empty", sound(0.0, 0)).unwrap().into_handle();
    assert_eq!(empty.channel(0), Some(&[][..]));
}

#[test]
fn get_shares_one_copy_and_insert_keeps_the_old_sound() {
    let store = Store::new(None);
    assert!(store.get("kick").is_none());
    let new = store.insert("kick".to_owned(), sound(1.0, 4)).unwrap();
    assert!(matches!(new, Inserted::New(_)));
    let old = store.insert("kick".to_owned(), sound(2.0, 4)).unwrap();
    assert!(matches!(old, Inserted::Existing(_)));

    let a = old.into_handle();
    let b = store.get("kick").unwrap();
    assert_eq!(first(&a), 1.0);
    assert_eq!(
        a.channel(0).unwrap().as_ptr(),
        b.channel(0).unwrap().as_ptr()
    );
    assert!(store.contains("kick"));
    assert_eq!(store.stats().sounds, 1);
}

#[test]
fn handles_outlive_remove_and_the_store() {
    let store = Store::new(None);
    let removed = put(&store, "a");
    let stored = put(&store, "b");
    assert!(store.remove("a"));
    assert!(!store.remove("a"));
    assert!(store.get("a").is_none());
    assert_eq!(store.stats().bytes_used, 8);
    drop(store);
    assert_eq!(first(&removed) + first(&stored.clone()), 2.0);
}

#[test]
fn a_released_forgotten_sound_is_freed_by_collect() {
    let store = Store::new(None);
    let handle = put(&store, "a");
    store.remove("a");
    drop(handle);
    // At least: this also frees orphans from tests running alongside.
    assert!(store.collect() >= 4);
    assert_eq!(store.stats().bytes_used, 0);
}

#[test]
fn load_runs_only_when_missing() {
    let store = Store::new(None);
    let loads = Cell::new(0);
    for _ in 0..3 {
        let handle = store
            .get_or_load(&"a", || {
                loads.set(loads.get() + 1);
                Ok::<_, Infallible>(sound(3.0, 1))
            })
            .unwrap();
        assert_eq!(first(&handle), 3.0);
    }
    assert_eq!(loads.get(), 1);
}

#[test]
fn a_failed_load_stores_nothing() {
    let store = Store::new(None);
    let failed = store.get_or_load(&"a", || Err("no file"));
    assert!(matches!(failed, Err(LoadError::Load("no file"))));
    assert!(!store.contains("a"));
    assert!(
        store
            .get_or_load(&"a", || Ok::<_, ()>(sound(1.0, 1)))
            .is_ok()
    );
}

#[test]
fn a_load_may_use_the_store_but_not_wait_for_itself() {
    let store = Store::new(None);
    let outer = store.get_or_load(&"outer", || {
        assert!(store.get("outer").is_none());
        let same = store.get_or_load(&"outer", || Ok::<_, Infallible>(sound(0.0, 1)));
        assert!(matches!(same, Err(LoadError::Cycle)));
        let inner = store.get_or_load(&"inner", || {
            let up = store.get_or_load(&"outer", || Ok::<_, Infallible>(sound(0.0, 1)));
            assert!(matches!(up, Err(LoadError::Cycle)));
            Ok::<_, Infallible>(sound(1.0, 1))
        });
        inner.map(|inner| sound(first(&inner) + 1.0, 1))
    });
    assert_eq!(first(&outer.unwrap()), 2.0);
}

#[test]
fn insert_during_a_load_wins() {
    let store = Store::new(None);
    let handle = store
        .get_or_load(&"a", || {
            store.insert("a", sound(1.0, 1)).unwrap();
            Ok::<_, Infallible>(sound(2.0, 1))
        })
        .unwrap();
    assert_eq!(first(&handle), 1.0);
}

#[test]
fn the_least_recently_used_sound_goes_first() {
    let store = Store::new(Some(12));
    for key in ["a", "b", "c"] {
        put(&store, key);
    }
    store.get("a");
    put(&store, "d");
    assert!(!store.contains("b"));
    put(&store, "e");
    assert!(!store.contains("c"));
    assert!(store.contains("a"));
    let stats = store.stats();
    assert_eq!((stats.dropped, stats.sounds, stats.bytes_used), (2, 3, 12));
}

#[test]
fn use_lasts_until_release() {
    let store = Store::new(Some(12));
    let a = put(&store, "a");
    let b = put(&store, "b");
    put(&store, "c");
    // Releases seen together must keep their order: c, then b, then a.
    drop(b);
    drop(a);
    put(&store, "d");
    assert!(!store.contains("c"));
    put(&store, "e");
    assert!(!store.contains("b"));
    assert!(store.contains("a"));
}

#[test]
fn held_sounds_stay_and_the_error_has_the_numbers() {
    let store = Store::new(Some(12));
    let held = put(&store, "held");
    let forgotten = put(&store, "forgotten");
    store.remove("forgotten");
    put(&store, "unused");

    let error = store.insert("big".to_owned(), sound(5.0, 2)).unwrap_err();
    assert_eq!(error.no_room, NoRoom { needed: 8, free: 4 });
    assert_eq!(error.sound.frames(), 2);
    assert!(store.contains("unused"), "a hopeless insert drops nothing");

    let load = store.get_or_load(&"big".to_owned(), || Ok::<_, ()>(sound(5.0, 2)));
    assert!(matches!(
        load,
        Err(LoadError::NoRoom(NoRoom { needed: 8, free: 4 }))
    ));

    drop(forgotten);
    assert!(store.insert("big".to_owned(), sound(5.0, 2)).is_ok());
    assert!(store.contains("held") && !store.contains("unused"));
    assert_eq!(first(&held), 1.0);
}

#[test]
fn pinned_sounds_stay_until_unpinned_or_removed() {
    let store = Store::new(Some(4));
    put(&store, "a");
    assert!(store.pin("a"));
    assert!(!store.pin("missing") && !store.unpin("missing"));
    assert!(store.insert("b".to_owned(), sound(1.0, 1)).is_err());
    assert!(store.unpin("a"));
    put(&store, "b");
    assert!(!store.contains("a"));

    store.pin("b");
    assert!(store.remove("b"));
    assert_eq!(store.stats().bytes_used, 0);
}

#[test]
fn the_limit_can_change() {
    let store = Store::new(None);
    let held = put(&store, "held");
    put(&store, "unused");
    assert_eq!(store.stats().limit, None);
    store.set_limit(Some(0));
    let stats = store.stats();
    assert_eq!(
        (stats.limit, stats.sounds, stats.bytes_used),
        (Some(0), 1, 4)
    );
    assert!(store.insert("new".to_owned(), sound(1.0, 1)).is_err());
    store.set_limit(None);
    put(&store, "new");
    assert_eq!(first(&held), 1.0);
}

#[test]
fn one_free_sound_is_found_among_many_held() {
    let count: u32 = if cfg!(miri) { 100 } else { 10_000 };
    let store = Store::new(Some(u64::from(count + 1) * 4));
    let held: Vec<Handle> = (0..count)
        .map(|key| store.insert(key, sound(1.0, 1)).unwrap().into_handle())
        .collect();
    for key in count..count + 100 {
        store.insert(key, sound(1.0, 1)).unwrap();
    }
    assert_eq!(store.stats().dropped, 99);
    assert!((0..count).all(|key| store.contains(&key)));
    drop(held);
}
