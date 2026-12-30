//! The monitor's memory in 4 KiB frames: a buddy allocator over one span of guest-physical addresses.
//!
//! It keeps physical addresses only, and reaches the memory through `reach`, so it stands as it is when the monitor moves
//! from the VMM's page tables to its own.

pub(crate) const FRAME: u64 = 4096;
/// Blocks of up to 2^14 frames, 64 MiB.
const ORDERS: usize = 15;
const NONE: u64 = u64::MAX;
/// What `state` says of a frame that begins a free block, with the block's order in the low bits.
const FREE: u8 = 0x80;

/// A physical address as a pointer that may be used now.
pub(crate) type Reach = fn(u64) -> *mut u8;

pub(crate) struct Frames {
    /// Of the first frame given out, `span.start` plus the room for `state`.
    base: u64,
    count: u64,
    /// Physical address of one byte for each frame.
    state: u64,
    /// The first free block of each order; its first 16 bytes are the next and the one before.
    free: [u64; ORDERS],
    /// So many of the largest blocks, from `base` on, are in no list yet, as nobody has needed them. Nothing is written to them before, for a
    /// host that gives memory in larger pieces than a page: a list of all of them would have it give the whole span at once.
    ahead: u64,
    left: u64,
    /// The fewest that were ever left.
    least: u64,
}

impl Frames {
    pub(crate) const EMPTY: Frames = Frames {
        base: 0,
        count: 0,
        state: 0,
        free: [NONE; ORDERS],
        ahead: 0,
        left: 0,
        least: 0,
    };

    /// # Safety
    /// `start..end`, whole frames, is memory nobody else uses, and `reach` works on all of it.
    pub(crate) unsafe fn new(start: u64, end: u64, reach: Reach) -> Frames {
        assert!(start.is_multiple_of(FRAME) && end.is_multiple_of(FRAME) && start < end);
        let all = (end - start) / FRAME;
        let states = all.div_ceil(FRAME);
        let count = all - states;
        let mut f = Frames {
            base: start + states * FRAME,
            count,
            state: start,
            ahead: count >> (ORDERS - 1),
            ..Self::EMPTY
        };
        // SAFETY: the caller's; `states` frames have room for `count` bytes.
        unsafe { reach(start).write_bytes(0, count as usize) };
        let mut at = f.ahead << (ORDERS - 1);
        while at < count {
            // Each is smaller than the one before, so it is aligned to its size.
            let order = (count - at).ilog2() as usize;
            f.push(at, order, reach);
            at += 1 << order;
        }
        f.left = count;
        f.least = count;
        f
    }

    /// Frames not given out.
    pub(crate) fn left(&self) -> u64 {
        self.left
    }

    /// How many frames the largest block has. 0: none is left.
    pub(crate) fn largest(&self) -> u64 {
        if self.ahead > 0 {
            return 1 << (ORDERS - 1);
        }
        let order = self.free.iter().rposition(|&first| first != NONE);
        order.map_or(0, |order| 1 << order)
    }

    /// The fewest that were left at any time.
    pub(crate) fn least(&self) -> u64 {
        self.least
    }

    fn state(&self, index: u64, reach: Reach) -> u8 {
        assert!(index < self.count);
        // SAFETY: `new` was given this memory, and the byte is one of the `count` there.
        unsafe { reach(self.state + index).read() }
    }

    fn set_state(&self, index: u64, state: u8, reach: Reach) {
        assert!(index < self.count);
        // SAFETY: as in `state`.
        unsafe { reach(self.state + index).write(state) };
    }

    /// The links in free block `index`: the next, and the one before.
    fn links(&self, index: u64, reach: Reach) -> [u64; 2] {
        assert!(index < self.count);
        // SAFETY: the frame is ours by `new`, free, and aligned.
        unsafe { reach(self.base + index * FRAME).cast::<[u64; 2]>().read() }
    }

    fn set_links(&self, index: u64, links: [u64; 2], reach: Reach) {
        assert!(index < self.count);
        // SAFETY: as in `links`.
        unsafe {
            reach(self.base + index * FRAME)
                .cast::<[u64; 2]>()
                .write(links)
        };
    }

    fn push(&mut self, index: u64, order: usize, reach: Reach) {
        let next = self.free[order];
        self.set_links(index, [next, NONE], reach);
        if next != NONE {
            self.set_links(next, [self.links(next, reach)[0], index], reach);
        }
        self.set_state(index, FREE | order as u8, reach);
        self.free[order] = index;
    }

    fn unlink(&mut self, index: u64, order: usize, reach: Reach) {
        let [next, before] = self.links(index, reach);
        if before == NONE {
            self.free[order] = next;
        } else {
            self.set_links(before, [next, self.links(before, reach)[1]], reach);
        }
        if next != NONE {
            self.set_links(next, [self.links(next, reach)[0], before], reach);
        }
        self.set_state(index, 0, reach);
    }

    /// The physical address of 2^`order` frames. They hold what was there before. Blocks are aligned to their size
    /// from `base`, not from 0.
    pub(crate) fn take(&mut self, order: usize, reach: Reach) -> Option<u64> {
        let from = match (order..ORDERS).find(|&o| self.free[o] != NONE) {
            Some(from) => from,
            None if order < ORDERS && self.ahead > 0 => {
                self.ahead -= 1;
                self.push(self.ahead << (ORDERS - 1), ORDERS - 1, reach);
                ORDERS - 1
            }
            None => return None,
        };
        let index = self.free[from];
        self.unlink(index, from, reach);
        for o in (order..from).rev() {
            self.push(index + (1 << o), o, reach);
        }
        self.left -= 1 << order;
        self.least = self.least.min(self.left);
        Some(self.base + index * FRAME)
    }

    /// The same for so many frames in a row, for good. Where that is more than the largest block has, they are such blocks that nobody has had yet.
    pub(crate) fn take_row(&mut self, frames: u64, reach: Reach) -> Option<u64> {
        let order = frames.next_power_of_two().ilog2() as usize;
        if order < ORDERS {
            return self.take(order, reach);
        }
        let blocks = frames.div_ceil(1 << (ORDERS - 1));
        self.ahead = self.ahead.checked_sub(blocks)?;
        self.left -= blocks << (ORDERS - 1);
        self.least = self.least.min(self.left);
        Some(self.base + (self.ahead << (ORDERS - 1)) * FRAME)
    }

    /// Takes back what `take` gave with the same order, or a part of that.
    pub(crate) fn give(&mut self, at: u64, order: usize, reach: Reach) {
        let mut index = (at - self.base) / FRAME;
        assert!(
            at >= self.base && index + (1 << order) <= self.count,
            "a frame that is not ours: {at:#x}"
        );
        assert!(self.state(index, reach) == 0, "given back twice: {at:#x}");
        self.left += 1 << order;
        let mut order = order;
        while order + 1 < ORDERS {
            let other = index ^ (1 << order);
            if other + (1 << order) > self.count || self.state(other, reach) != FREE | order as u8 {
                break;
            }
            self.unlink(other, order, reach);
            index &= !(1 << order);
            order += 1;
        }
        self.push(index, order, reach);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reach(a: u64) -> *mut u8 {
        a as *mut u8
    }

    /// Takes and gives blocks at random: none overlap, all come back, and the whole joins up again.
    #[test]
    fn blocks_never_overlap_and_join_again() {
        for frames in [2u64, 3, 700, 5000] {
            let memory = vec![0u8; ((frames + 1) * FRAME) as usize];
            let start = (memory.as_ptr() as u64).next_multiple_of(FRAME);
            // SAFETY: the frames lie inside `memory`.
            let mut f = unsafe { Frames::new(start, start + frames * FRAME, reach) };
            let all = f.left();
            let mut least = all;
            let mut owner = vec![0u32; frames as usize];
            let mut held: Vec<(u64, usize)> = vec![];
            let mut seed = 1u64;
            let mut random = |n: u64| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (seed >> 33) % n
            };
            for step in 1..20_000u32 {
                if random(5) < 3 || held.is_empty() {
                    let order = random(6) as usize;
                    let Some(at) = f.take(order, reach) else {
                        continue;
                    };
                    let first = ((at - start) / FRAME) as usize;
                    for o in &mut owner[first..first + (1 << order)] {
                        assert_eq!(*o, 0);
                        *o = step;
                    }
                    held.push((at, order));
                } else {
                    let (at, order) = held.swap_remove(random(held.len() as u64) as usize);
                    let first = ((at - start) / FRAME) as usize;
                    owner[first..first + (1 << order)].fill(0);
                    // SAFETY: the block is this test's until the next line.
                    unsafe { reach(at).write_bytes(0xff, (FRAME << order) as usize) };
                    f.give(at, order, reach);
                }
                assert_eq!(
                    f.left(),
                    all - held.iter().map(|h| 1u64 << h.1).sum::<u64>()
                );
                least = least.min(f.left());
                assert_eq!(f.least(), least);
            }
            for (at, order) in held {
                f.give(at, order, reach);
            }
            assert_eq!(f.largest(), 1 << all.ilog2(), "{frames} frames");
            let mut largest = 0;
            while f.take(all.ilog2() as usize, reach).is_some() {
                largest += 1;
            }
            assert_eq!(largest, 1, "{frames} frames");
        }
    }

    /// A table for all of a large guest's memory is larger than any block: 8 bytes for each page make 80 MiB for 40 GiB.
    #[test]
    fn a_row_of_frames_may_be_longer_than_the_largest_block() {
        const BLOCK: u64 = 1 << (ORDERS - 1);
        // Reserved memory, of which only a few pages are ever touched.
        let memory = vec![0u8; ((4 * BLOCK + 100) * FRAME) as usize];
        let start = (memory.as_ptr() as u64).next_multiple_of(FRAME);
        // SAFETY: the frames lie inside `memory`.
        let mut f = unsafe { Frames::new(start, start + (4 * BLOCK + 90) * FRAME, reach) };
        let all = f.left();
        let one = f.take(ORDERS - 1, reach).unwrap();
        let row = f.take_row(BLOCK + 1, reach).unwrap();
        assert_eq!(f.left(), all - 3 * BLOCK);
        assert_eq!(row + 2 * BLOCK * FRAME, one);
        assert_eq!(f.take_row(BLOCK + 1, reach), None);
        // The rest is as it was.
        let last = f.take_row(BLOCK, reach).unwrap();
        assert_eq!(last + BLOCK * FRAME, row);
        f.give(one, ORDERS - 1, reach);
        f.give(last, ORDERS - 1, reach);
        assert_eq!(f.left(), all - 2 * BLOCK);
    }

    /// Large pieces of all sizes and runs of small ones come and go, and fill half of the memory or more. With the frames behind the last one that
    /// a piece needs given back at once, the largest block had 64 to 256 KiB after 65,000 of these, and requests failed.
    #[test]
    fn a_heap_that_things_come_and_go_in_keeps_its_large_blocks() {
        const ALL: u64 = 1 << 15;
        let memory = vec![0u8; ((ALL + 1024) * FRAME) as usize];
        let start = (memory.as_ptr() as u64).next_multiple_of(FRAME);
        for share in [50, 70] {
            // SAFETY: the frames lie inside `memory`.
            let mut f = unsafe { Frames::new(start, start + (ALL + 8) * FRAME, reach) };
            let mut seed = 1u64;
            let mut random = |n: u64| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (seed >> 33) % n
            };
            let mut held: Vec<(u64, usize)> = vec![];
            let most = ALL * share / 100;
            for step in 0..300_000 {
                let count = if random(5) < 3 {
                    1 << random(4).min(random(5))
                } else {
                    let least = 2 << random(6).min(random(6));
                    least + 1 + random(least)
                };
                let order = count.next_power_of_two().ilog2() as usize;
                while f.count - f.left() + (1 << order) > most {
                    let (at, order) = held.swap_remove(random(held.len() as u64) as usize);
                    f.give(at, order, reach);
                }
                let at = f.take(order, reach);
                held.push((at.expect("there is room"), order));
                assert!(f.largest() >= ALL / 16, "{} at {step}", f.largest());
            }
        }
    }

    /// The largest blocks are written to one by one, as they are needed, and are free all along. What is given out is the same, frame for frame,
    /// as with all of them in the list from the start.
    #[test]
    fn a_large_block_is_not_written_to_before_it_is_needed() {
        const WHOLE: u64 = 1 << (ORDERS - 1);
        const REST: u64 = WHOLE / 2 + 5;
        let all = 3 * WHOLE + REST;
        let span = (all + 16) * FRAME;
        // Zeros that the host gives as they are touched.
        let memory = [0; 2].map(|_| vec![0u8; (span + FRAME) as usize]);
        let [mut late, mut early] = memory.each_ref().map(|memory| {
            let start = (memory.as_ptr() as u64).next_multiple_of(FRAME);
            // SAFETY: the frames lie inside `memory`.
            unsafe { Frames::new(start, start + span, reach) }
        });
        let all = late.left();
        assert_eq!((late.ahead, late.largest()), (3, WHOLE));
        assert!(late.count >= 3 * WHOLE + REST);
        for block in 0..core::mem::take(&mut early.ahead) {
            early.push(block * WHOLE, ORDERS - 1, reach);
        }
        let mut seed = 1u64;
        let mut random = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut held: Vec<(u64, usize)> = vec![];
        let mut fewest = 3;
        for step in 0..60_000u64 {
            // More is asked for as time goes by, until there is nothing left.
            if held.is_empty() || random(60_000) < 25_000 + step / 2 {
                let order = random(ORDERS as u64).min(random(ORDERS as u64)) as usize;
                let at = late.take(order, reach).map(|at| at - late.base);
                assert_eq!(at, early.take(order, reach).map(|at| at - early.base));
                held.extend(at.map(|at| (at, order)));
            } else {
                let (at, order) = held.swap_remove(random(held.len() as u64) as usize);
                late.give(late.base + at, order, reach);
                early.give(early.base + at, order, reach);
            }
            assert_eq!(late.left(), early.left());
            assert_eq!(late.largest(), early.largest());
            for block in 0..late.ahead {
                assert_eq!(late.links(block * WHOLE, reach), [0; 2], "at {step}");
            }
            fewest = fewest.min(late.ahead);
        }
        assert_eq!(fewest, 0, "the test never came to the last block");
        for (at, order) in held {
            late.give(late.base + at, order, reach);
        }
        assert_eq!((late.left(), late.largest()), (all, WHOLE));
    }

    #[test]
    #[should_panic(expected = "given back twice")]
    fn a_free_block_is_not_taken_back() {
        let memory = vec![0u8; 64 * FRAME as usize];
        let start = (memory.as_ptr() as u64).next_multiple_of(FRAME);
        // SAFETY: the frames lie inside `memory`.
        let mut f = unsafe { Frames::new(start, start + 60 * FRAME, reach) };
        let a = f.take(0, reach).unwrap();
        f.give(a, 0, reach);
        f.give(a, 0, reach);
    }
}
