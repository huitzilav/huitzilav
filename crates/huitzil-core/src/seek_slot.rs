// SPDX-License-Identifier: MPL-2.0
//! Single-slot "latest seek wins" coordinator for scrubbing.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Single pending seek target with a monotonic generation counter.
///
/// `SeekSlot` is `Send + Sync` and intended to be shared between a UI/control thread and a
/// demux/decode thread via `Arc<SeekSlot>`. It does not know about transports; the host pairs it
/// with a transport interrupter (such as `huitzil_transport_http::Interrupter`) to cancel obsolete
/// in-flight reads.
///
/// # Intended host loop
///
/// **UI / control thread (on each scrub input):** interrupt first, then post. The demux thread
/// takes a target only after its `post`, and rearms after `take`, so a target's own interrupt
/// can never arrive after its `rearm()`. The reverse order can fail the newest seek with
/// `Interrupted` after it was already taken, leaving nothing to take and every read failing.
/// ```ignore
/// interrupter.interrupt();
/// let _gen = seek_slot.post(target_us);
/// ```
///
/// **Demux thread:**
/// ```ignore
/// loop {
///     if let Some((gen, target_us)) = seek_slot.take() {
///         interrupter.rearm();
///         if !seek_slot.is_current(gen) {
///             continue; // a newer target was posted meanwhile: take it instead
///         }
///         match demuxer.seek(target_us) {
///             Ok(_) => active_gen = gen,
///             Err(Error::Io(IoError::Interrupted)) => continue, // loop to take() newest target
///             Err(e) => return Err(e),
///         }
///     }
///     match demuxer.read_packet() {
///         Ok(Some(pkt)) => {
///             if !seek_slot.is_current(active_gen) {
///                 // Drop stale packet/decoder output; loop to take() newest target.
///                 continue;
///             }
///             // Forward packet to decoder...
///         }
///         Ok(None) => break,
///         Err(Error::Io(IoError::Interrupted)) => continue, // loop to take() newest target
///         Err(e) => return Err(e),
///     }
/// }
/// ```
#[derive(Debug, Default)]
pub struct SeekSlot {
    generation: AtomicU64,
    pending: Mutex<Option<(u64, i64)>>,
}

impl SeekSlot {
    /// Creates a new `SeekSlot` at generation `0` with no pending target.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            pending: Mutex::new(None),
        }
    }

    /// Stores `target_us` as the newest pending seek target, replacing any older unconsumed
    /// target, and increments the generation counter.
    ///
    /// Returns the new generation number.
    pub fn post(&self, target_us: i64) -> u64 {
        let mut guard = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        *guard = Some((generation, target_us));
        generation
    }

    /// Returns and clears the newest pending `(generation, target_us)`, or `None` if no new
    /// seek target has been posted since the last `take`.
    #[must_use]
    pub fn take(&self) -> Option<(u64, i64)> {
        let mut guard = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.take()
    }

    /// Returns the current generation number (`0` before the first [`SeekSlot::post`]).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Returns `true` if `generation` matches the current generation.
    #[must_use]
    pub fn is_current(&self, generation: u64) -> bool {
        self.generation() == generation
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::*;

    #[test]
    fn seek_slot_initial_state() {
        let slot = SeekSlot::new();
        assert_eq!(slot.generation(), 0);
        assert!(slot.is_current(0));
        assert!(!slot.is_current(1));
        assert_eq!(slot.take(), None);
    }

    #[test]
    fn seek_slot_coalesces_to_latest_target() {
        let slot = SeekSlot::new();
        let g1 = slot.post(10_000_000);
        let g2 = slot.post(50_000_000);
        let g3 = slot.post(25_000_000);

        assert_eq!(g1, 1);
        assert_eq!(g2, 2);
        assert_eq!(g3, 3);
        assert_eq!(slot.generation(), 3);
        assert!(!slot.is_current(g1));
        assert!(!slot.is_current(g2));
        assert!(slot.is_current(g3));

        assert_eq!(slot.take(), Some((3, 25_000_000)));
        assert_eq!(slot.take(), None);
        assert!(slot.is_current(3));
    }

    #[test]
    fn seek_slot_concurrent_posts_and_takes() {
        let slot = Arc::new(SeekSlot::new());
        let barrier = Arc::new(Barrier::new(2));
        let total_posts: i64 = 500;

        let slot_poster = Arc::clone(&slot);
        let barrier_poster = Arc::clone(&barrier);
        let poster = thread::spawn(move || {
            barrier_poster.wait();
            let mut last_gen = 0;
            for i in 1..=total_posts {
                let g = slot_poster.post(i * 1_000);
                assert!(g > last_gen);
                last_gen = g;
            }
            last_gen
        });

        barrier.wait();
        let mut last_seen_gen = 0u64;
        let mut last_seen_target = 0i64;
        let mut takes = 0usize;
        while last_seen_gen < total_posts as u64 {
            if let Some((g, target)) = slot.take() {
                assert!(g > last_seen_gen);
                assert_eq!(target, g as i64 * 1_000);
                last_seen_gen = g;
                last_seen_target = target;
                takes += 1;
            } else {
                thread::yield_now();
            }
        }

        let final_gen = poster.join().expect("poster thread should not panic");
        assert_eq!(final_gen, total_posts as u64);
        assert_eq!(last_seen_gen, final_gen);
        assert_eq!(last_seen_target, total_posts * 1_000);
        assert!(slot.is_current(final_gen));
        assert!(takes >= 1);
        assert_eq!(slot.take(), None);
    }
}
