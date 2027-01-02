//! Room in one piece, for a unit that is longer than any piece that is free.
//!
//! The units of a page were made at different times, so they lie all over the area, and dropping the oldest pages leaves short pieces
//! everywhere: a long one comes about when nearly everything is gone. So whoever needs one has those units go that lie next to each
//! other, whatever their pages, in the next stretch of the area that is long enough. It begins behind the piece that the last one was for, so that it's not
//! always the same ones that go. Until its maker comes for it, it is held for it, or others would take a piece out of it, and whoever
//! comes back late would find it too short each time: see [`Extents::hold`](crate::extents::Extents::hold). Of many stretches to take the one with the fewest units, or with those that sleep, saves nothing: they
//! are all alike.
//!
//! What a unit has beside its own memory, as the gates of its entries, lies on [shelves](crate::extents) that the search passes by, as the whole unit would go
//! for 64 bytes. A page that comes from the translation file is one unit with hundreds of entries, and while its gates lay in any hole, one of them was in
//! the way within a second or two: in a start of macOS that was
//! short of room 944 MiB of units came again in 20 minutes, and 151 MiB since.

use alloc::vec::Vec;
use core::ops::Range;

use crate::lock::Guard;
use crate::pages::Number;
use crate::soon::Went;
use crate::x86::Guesses;
use crate::{BITE, Block, Cache, GRAIN, Inner, Key, LINKS_AT_ONCE, Moment, Steps, Why};

/// So many units and free pieces are looked at for a stretch: some hundred microseconds, and enough for the smallest units in 256 KiB.
const LOOKED: usize = 1 << 12;
/// So often a stretch is looked for of which nobody takes a piece while it is found.
const TAKEN: usize = 8;
/// So many bytes get free at once at least, or a 64th of the area if that is less, if somebody asks while another vCPU still waits for its own.
/// Before any can be used all vCPUs have to let go, which takes as long for one unit of the usual 1,300 as for all these. More would take the
/// lock for longer, and throw out what others still use. That is so of these too, so one that is alone at it gets no more than it needs.
const WIDE: u32 = 32 << 10;
/// The search goes on so far behind a place that somebody is about to use.
const FURTHER: u32 = 4096;

impl Cache {
    /// Has the units go that are in the way of `len` bytes in one piece, and if little is free in all, the oldest pages too, so that not
    /// each unit needs this. Returns when that is free, or the lock if there is no such stretch. If the vCPU is called before the oldest
    /// have gone, there is none yet.
    pub(crate) fn make_stretch<'a>(
        &'a self,
        mut inner: Guard<'a, Inner>,
        key: &Key,
        len: u32,
        is_called: &mut dyn FnMut() -> bool,
    ) -> Result<Moment, Guard<'a, Inner>> {
        let level = crate::level(key.ctx);
        let space = &self.spaces[level];
        if space.hold_free(len, *key) {
            return Ok(Moment::PAST);
        }
        // Another vCPU came to the same page and has just cleared a piece: that is as good, once all have let go.
        if space.is_held(len, key) && !self.passed(inner.last_stretch) {
            return Ok(inner.last_stretch);
        }
        let enough = u64::from(self.codes[level].len() >> BITE);
        let lacks = |inner: &Inner, _| space.free() + u64::from(inner.unfreed[level]) < enough;
        let stops;
        (inner, stops) = self.cut_oldest(inner, level..level + 1, Why::Code, lacks, is_called);
        if stops {
            return Ok(self.all_free(&inner));
        }
        let is_alone = self.passed(inner.last_stretch);
        let wide = if is_alone { 0 } else { WIDE.min(enough as u32) };
        let Some(Range { start, end }) = self.hold_stretch(&mut inner, level, key, (len, wide))
        else {
            return Err(inner);
        };
        // Those of a page go together, or it would get a new list of its entries for each.
        let mut units = inner.units_in(level, start..end);
        units.sort_unstable();
        units.dedup_by_key(|unit| unit.slot);
        let (mut slots, mut went, mut steps) = (Vec::new(), 0, Steps::begin());
        for its in units.chunk_by(|a, b| a.page == b.page) {
            loop {
                // Others had the lock in between, and the unit may have gone, and another one be in its slot.
                let stays = |unit: &&Lying| inner.is_there(level, unit);
                slots.clear();
                slots.extend(its.iter().filter(stays).map(|unit| unit.slot));
                // Thousands may lead to one, and all others wait for the lock while those are cut.
                let Some(&first) = slots.first() else { break };
                let key = inner.placed.of(first).key();
                if !inner.thin_some(&key, &slots, LINKS_AT_ONCE, false) {
                    break;
                }
                steps.done += 1;
                let stops;
                (inner, stops) = inner.give_way_and(|| steps.are_enough() && is_called());
                if stops {
                    return Ok(self.all_free(&inner));
                }
            }
            let before = inner.unfreed[level];
            let is_in_the_way = |unit: &Lying| {
                let (from, len) = inner.memory_of(unit.slot);
                (from..from + len).contains(&unit.at)
            };
            let how = if its.iter().any(is_in_the_way) {
                Went::InTheWay
            } else {
                Went::ByBlock
            };
            self.cut_some(&mut inner, &slots, how);
            went += u64::from(inner.unfreed[level] - before);
            inner = inner.give_way();
        }
        inner.note_go(len.into(), went);
        let free = self.all_free(&inner);
        inner.last_stretch = free;
        Ok(free)
    }

    /// The next stretch, held for a page.
    fn hold_stretch(
        &self,
        inner: &mut Inner,
        level: usize,
        key: &Key,
        (len, wide): (u32, u32),
    ) -> Option<Range<u32>> {
        let space = &self.spaces[level];
        space.let_go(Some((key, len)));
        for _ in 0..TAKEN {
            let stretch = inner.next_stretch(level, len.max(wide), true);
            let stretch = stretch.or_else(|| inner.next_stretch(level, len, true));
            let stretch = stretch.or_else(|| {
                // It may all be held for some who never came.
                space.let_go(None);
                inner.next_stretch(level, len, true)
            });
            let stretch = stretch.or_else(|| inner.next_stretch(level, len, false))?;
            let its = stretch.start..stretch.start + len.next_multiple_of(GRAIN);
            space.hold(*key, its.clone());
            // Without this lock somebody may have taken a piece of it meanwhile.
            if inner.is_known(level, its) {
                return Some(stretch);
            }
        }
        space.let_go(Some((key, len)));
        None
    }

    /// Cuts off units of one page for their room.
    fn cut_some(&self, inner: &mut Inner, slots: &[u32], went: Went) {
        let Some(&first) = slots.first() else {
            return;
        };
        let key = inner.placed.of(first).key();
        if !inner.has_others(&key, slots) {
            inner.remember(&key);
        }
        self.cut_for(inner, key, Some(slots), Why::Code, Some(went));
    }
}

/// A unit of a stretch: that it has, or something of its own that lies there.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Lying {
    page: Number,
    slot: u32,
    at: u32,
}

impl Inner {
    /// Counts a call of [`Cache::make_room`] by the bytes that were asked for and those that went.
    pub(crate) fn note_go(&mut self, asked: u64, went: u64) {
        if went > self.largest_go[1] {
            self.largest_go = [asked, went];
        }
    }

    /// The part of the area that begins at a place or goes on there: where it ends, and the slot of whose it is, unless it's free. `None`:
    /// nobody knows, as somebody is about to place something there.
    fn part_at(&self, level: usize, at: u32) -> Option<(u32, Option<u32>)> {
        if let Some(len) = self.code[level].space.free_at(at) {
            return Some((at + len, None));
        }
        let slot = self.placed.last_at(level, at)?;
        let unit = self.placed.get(slot)?;
        if crate::level(unit.key().ctx) != level {
            return None;
        }
        let own = self.memory_of(slot);
        let gates = self.blocks(level, slot).map(|block| (block, Block::LEN));
        let guesses = self.guess_blocks(slot).map(|block| (block, Guesses::LEN));
        let mut all = core::iter::once(own).chain(gates).chain(guesses);
        let end = all.find_map(|(from, len)| {
            let to = from + len.next_multiple_of(GRAIN);
            (from..to).contains(&at).then_some(to)
        });
        Some((end?, Some(slot)))
    }

    /// The units that are in the way in a part of the area.
    fn units_in(&self, level: usize, part: Range<u32>) -> Vec<Lying> {
        let (mut units, mut at) = (Vec::new(), part.start);
        while at < part.end
            && let Some((to, whose)) = self.part_at(level, at)
        {
            if let Some(slot) = whose.filter(|&slot| self.placed[slot].is_live()) {
                let page = self.placed[slot].page;
                units.push(Lying { page, slot, at });
            }
            at = to;
        }
        units
    }

    /// Whether a unit is still there.
    fn is_there(&self, level: usize, unit: &Lying) -> bool {
        let whose = self.part_at(level, unit.at).and_then(|(_, whose)| whose);
        let is_its = |slot: u32| self.placed[slot].is_live() && self.placed[slot].page == unit.page;
        whose == Some(unit.slot) && is_its(unit.slot)
    }

    /// Whether all of a part of the area is units' or free.
    fn is_known(&self, level: usize, part: Range<u32>) -> bool {
        let mut at = part.start;
        while at < part.end {
            let Some((to, _)) = self.part_at(level, at) else {
                return false;
            };
            at = to;
        }
        true
    }

    /// At least `len` bytes in one piece, all of them units' or free and held for nobody, behind the last such piece. It `passes`
    /// by the shelves on which the blocks of units lie, as a whole unit goes for each block.
    fn next_stretch(&mut self, level: usize, len: u32, passes: bool) -> Option<Range<u32>> {
        let end = self.code[level].area.len() / GRAIN * GRAIN;
        let mut at = self.swept[level];
        let mut start = at;
        for _ in 0..LOOKED {
            if at >= end {
                (start, at) = (0, 0);
            }
            if passes && let Some(end) = self.code[level].space.shelves_at(at) {
                (start, at) = (end, end);
                continue;
            }
            match self.part_at(level, at) {
                Some((to, _)) => at = to,
                None => {
                    at += FURTHER;
                    start = at;
                }
            }
            if at - start >= len {
                if let Some(end) = self.code[level].space.held_in(&(start..at)) {
                    (start, at) = (end, end);
                    continue;
                }
                // What its last unit leaves behind that is the first part of the next one, or it would stay free and too short.
                self.swept[level] = start + len.next_multiple_of(GRAIN);
                return Some(start..at);
            }
        }
        None
    }
}
