//! Lines of code that a program says it has written (`ic ivau`). Those who write code as they run put function behind function into
//! pages that are run all the time, by other vCPUs too. So the units that cover none of the lines stay as they are, with all that leads
//! there, and so do those whose words are the same.
use alloc::vec::Vec;
use core::ops::Bound;

use crate::moments::Dropped;
use crate::{Cache, Moment, NONE, PAGE, Why, first_of};

/// The bytes of a line: what `CTR_EL0` tells programs that an `ic ivau` is for.
pub const LINE: u64 = 64;
const LINES: u64 = PAGE / LINE;
const WORDS_IN: u64 = LINE / 4;

/// Some lines of the 16 KiB of memory from an address on.
#[derive(Clone, Copy, Debug, Default)]
pub struct Lines {
    at: u64,
    named: [u64; LINES.div_ceil(64) as usize],
}

impl Lines {
    /// The line that this physical address is in.
    pub fn of(pa: u64) -> Lines {
        let mut lines = Lines {
            at: pa & !(PAGE - 1),
            ..Lines::default()
        };
        lines.add(pa);
        lines
    }

    /// The line of another address as well. False if that is not in the same 16 KiB.
    pub fn add(&mut self, pa: u64) -> bool {
        let line = pa.wrapping_sub(self.at) / LINE;
        if line >= LINES {
            return false;
        }
        self.named[(line / 64) as usize] |= 1 << (line % 64);
        true
    }

    /// Whether some of the words from `start` to `end` of what begins at `frame` are in the lines.
    pub(crate) fn have(&self, frame: u64, (start, end): (u32, u32)) -> bool {
        let line = |word: u32| ((frame - self.at) / 4 + u64::from(word)) / WORDS_IN;
        let mut its = line(start)..=line(end.max(start + 1) - 1);
        its.any(|line| {
            let named = self.named.get((line / 64) as usize);
            named.is_some_and(|named| named >> (line % 64) & 1 != 0)
        })
    }
}

impl Cache {
    /// The bytes of these lines may have changed, and those who changed them have come to the `dsb` behind their `ic ivau`s: drops each unit that was made
    /// from words in one of the lines, if what it was made from is another now. `read` copies the words from a physical address on, or
    /// says that it can't. Every page copied before this has to be copied again.
    ///
    /// Not a page goes to sleep, so whoever runs the others of its units doesn't notice.
    pub fn drop_lines(
        &self,
        lines: &Lines,
        mut read: impl FnMut(u64, &mut [u32]) -> bool,
    ) -> Moment {
        // A program's pages may be smaller.
        let frames = lines.at..=lines.at + PAGE - 1;
        let dropped = Dropped::Frames(frames.clone());
        let mut words = Vec::new();
        let mut inner = self.inner.lock();
        inner.forget(&frames);
        inner.note_written(lines.at);
        // First: a unit placed from here on is made of a copy taken from here on.
        inner.recent.note(self.moments.next(), dropped.clone());
        self.reclaim(&mut inner);
        inner.compared.push(lines.at);
        let mut last = Bound::Included(first_of(lines.at));
        while let Some((&key, page)) = inner.pages.range((last, Bound::Unbounded)).next()
            && frames.contains(&key.frame)
        {
            last = Bound::Excluded(key);
            let is_named = |slot: u32| {
                let source = inner.placed.of(slot).notes().source;
                source.ranges().any(|words| lines.have(key.frame, words))
            };
            // By its entries, as a sorted list of the units would take longer than the looks at them.
            let (mut named, mut before): (Vec<u32>, u32) = (Vec::new(), NONE);
            for start in page.starts.iter() {
                if start.slot != before && is_named(start.slot) && !named.contains(&start.slot) {
                    named.push(start.slot);
                }
                before = start.slot;
            }
            if let Some(code) = inner.code_at(&key) {
                code.set_digest(None);
            }
            for slot in inner.regions_with(&key, |words| lines.have(key.frame, words)) {
                let is_same = inner.is_region_still(slot, &mut words, &mut read);
                if !is_same {
                    inner.cut_region(slot);
                }
            }
            named.retain(|&slot| {
                let (unit, since) = (inner.placed.of(slot), self.moments.now());
                let is_same = unit
                    .notes()
                    .source
                    .is_still(&mut words, |start, words| read(key.at(start), words));
                if is_same {
                    unit.is_right(since);
                }
                !is_same
            });
            if !named.is_empty() {
                named.sort_unstable();
                inner.tagged.remove(key.frame);
                self.cut(&mut inner, key, Some(&named), Why::Changed);
            }
            self.retire_regions(&mut inner);
            inner = inner.give_way();
        }
        if let Some(at) = inner.compared.iter().position(|&at| at == lines.at) {
            inner.compared.swap_remove(at);
        }
        // Another vCPU may have dropped the unit before, and somebody may be in it still.
        inner.last_retired(&dropped, &self.moments)
    }
}
