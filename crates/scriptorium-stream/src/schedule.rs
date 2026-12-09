//! Serving the neediest of many streams first.

use std::time::Duration;

/// How full a stream is and when to call `fill` again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Need {
    /// Seconds loaded ahead of the reader. 0 while it waits for a seek.
    pub buffered: f64,
    /// The same as a part of the lane, 0.0 to 1.0.
    pub fullness: f32,
    /// Sort key for [`next_up`], in seconds. Lower is more urgent. A prepared
    /// place ranks behind every stream less than half full.
    pub urgency: f64,
    /// When to call `fill` again.
    pub again: Again,
}

/// When to call `fill` again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Again {
    /// There is work now.
    Now,
    /// There will be room for a step after this long.
    After(Duration),
    /// The source said "not yet". See [`Feeder::wake`](crate::Feeder::wake).
    NotYet,
    /// Nothing to do until a command arrives.
    Idle,
}

/// What a thread that feeds many streams should do next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Next {
    /// Call `fill` on the stream with this index.
    Serve(usize),
    /// Nothing to do for this long: 1 to 10 ms, so that commands are seen.
    Wait(Duration),
}

/// Picks the most urgent stream that has work now.
pub fn next_up(needs: impl IntoIterator<Item = Need>) -> Next {
    let mut best: Option<(usize, f64)> = None;
    let mut wait = Duration::from_millis(10);
    for (i, need) in needs.into_iter().enumerate() {
        match need.again {
            Again::Now if best.is_none_or(|(_, u)| need.urgency < u) => {
                best = Some((i, need.urgency));
            }
            Again::After(time) => wait = wait.min(time),
            _ => {}
        }
    }
    match best {
        Some((i, _)) => Next::Serve(i),
        None => Next::Wait(wait.max(Duration::from_millis(1))),
    }
}
