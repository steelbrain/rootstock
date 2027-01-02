//! What is known about a few frames, which others can ask about without the cache's lock.
//!
//! Most units are made of frames about which nothing is known, and whoever makes one asks each time.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, btree_map::Entry};
use alloc::sync::Arc;
use core::ops::Deref;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::PAGE;
use crate::orders::{room, step};

const PLACES: usize = 1 << 13;

/// How many of the frames there are that have one place, by a hash.
struct Counts(Box<[AtomicU32]>);

impl Counts {
    fn of(&self, frame: u64) -> &AtomicU32 {
        let place = (frame / PAGE).wrapping_mul(0x9e37_79b9_7f4a_7c15)
            >> (u64::BITS - self.0.len().ilog2());
        &self.0[place as usize]
    }

    /// Only whoever has the map changes a count.
    fn set(&self, frame: u64, to: impl Fn(u32) -> u32) {
        let count = self.of(frame);
        step();
        count.store(to(count.load(Ordering::Relaxed)), Ordering::Relaxed);
    }
}

/// A map of frames. Reading it is as with any other.
pub(crate) struct Frames<V> {
    of: BTreeMap<u64, V>,
    counts: Arc<Counts>,
    /// Where [`Frames::remove_next`] goes on.
    next: u64,
}

/// Tells whoever doesn't have the map which frames are not in it.
pub(crate) struct Absent(Arc<Counts>);

impl Absent {
    /// Whether the frame is not in the map, as somebody would find it who took the lock now. False says nothing.
    pub(crate) fn has(&self, frame: u64) -> bool {
        step();
        // What this vCPU knows of has happened before, so it sees at least that; and what it doesn't know of, it could have
        // been too early for with the lock as well.
        self.0.of(frame).load(Ordering::Relaxed) == 0
    }
}

impl<V> Frames<V> {
    pub(crate) fn new() -> Frames<V> {
        let counts = (0..room(PLACES)).map(|_| AtomicU32::new(0)).collect();
        Frames {
            of: BTreeMap::new(),
            counts: Arc::new(Counts(counts)),
            next: 0,
        }
    }

    /// Another map that has its counts together with this one, as they take 32 KiB: whoever finds a frame [`Absent`] finds it in neither.
    pub(crate) fn beside<W>(&self) -> Frames<W> {
        Frames {
            of: BTreeMap::new(),
            counts: self.counts.clone(),
            next: 0,
        }
    }

    pub(crate) fn absent(&self) -> Absent {
        Absent(self.counts.clone())
    }

    pub(crate) fn get_mut(&mut self, frame: u64) -> Option<&mut V> {
        self.of.get_mut(&frame)
    }

    pub(crate) fn get_or_insert_with(&mut self, frame: u64, new: impl FnOnce() -> V) -> &mut V {
        match self.of.entry(frame) {
            Entry::Occupied(there) => there.into_mut(),
            Entry::Vacant(free) => {
                self.counts.set(frame, |count| count + 1);
                free.insert(new())
            }
        }
    }

    pub(crate) fn remove(&mut self, frame: u64) {
        if self.of.remove(&frame).is_some() {
            self.counts.set(frame, |count| count - 1);
        }
    }

    /// Removes the frame behind the one that this removed last, so that each has its turn, and gives what was noted for it.
    pub(crate) fn remove_next(&mut self) -> Option<(u64, V)> {
        let next = self.of.range(self.next..).next();
        let (&frame, _) = next.or_else(|| self.of.first_key_value())?;
        self.next = frame + 1;
        let value = self.of.remove(&frame)?;
        self.counts.set(frame, |count| count - 1);
        Some((frame, value))
    }

    pub(crate) fn clear(&mut self) {
        while let Some((frame, _)) = self.of.pop_first() {
            self.counts.set(frame, |count| count - 1);
        }
    }
}

impl<V> Deref for Frames<V> {
    type Target = BTreeMap<u64, V>;
    fn deref(&self) -> &BTreeMap<u64, V> {
        &self.of
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_absent_until_it_comes_and_again_once_it_has_gone() {
        let mut frames = Frames::new();
        let absent = frames.absent();
        // More than there are places, so some have one together.
        let all = || (0..PLACES as u64 * 2).map(|n| n * PAGE);
        assert!(all().all(|frame| absent.has(frame)));
        for frame in all() {
            *frames.get_or_insert_with(frame, || 0) += 1;
            *frames.get_or_insert_with(frame, || 0) += 1;
            assert!(!absent.has(frame));
        }
        assert!(frames.values().all(|&times| times == 2));
        for frame in all().step_by(2) {
            frames.remove(frame);
            frames.remove(frame);
        }
        assert!(all().skip(1).step_by(2).all(|frame| !absent.has(frame)));
        assert!(all().any(|frame| absent.has(frame)));
        frames.clear();
        assert!(all().all(|frame| absent.has(frame)));
    }

    #[test]
    fn each_frame_goes_in_its_turn_to_make_place_and_those_that_came_since_after_them() {
        let mut frames = Frames::new();
        assert_eq!(frames.remove_next(), None);
        for frame in 1..=4 {
            frames.get_or_insert_with(frame * PAGE, || ());
        }
        let absent = frames.absent();
        for (gone, comes) in [(1, 1), (2, 7), (3, 2), (4, 0), (7, 9), (9, 3), (0, 5)] {
            assert_eq!(frames.remove_next(), Some((gone * PAGE, ())));
            assert!(absent.has(gone * PAGE));
            frames.get_or_insert_with(comes * PAGE, || ());
        }
        assert_eq!(frames.len(), 4);
    }

    #[test]
    fn a_frame_is_absent_once_no_map_beside_the_other_has_it() {
        let mut one = Frames::new();
        let mut other = one.beside();
        let absent = other.absent();
        one.get_or_insert_with(PAGE, || 0);
        other.get_or_insert_with(PAGE, || ());
        one.clear();
        assert!(!absent.has(PAGE));
        other.remove(PAGE);
        assert!(absent.has(PAGE));
    }
}
