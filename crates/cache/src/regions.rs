//! Regions: units with words of several pages (docs/interfaces.md, section 7, "An optimized second version of hot code").
//!
//! Its words are counted through all of its pages, one after the other, 4,096 for each, wherever they are: the first word of the second
//! page is 4,096. The first page is the one where it is entered, and what is counted in bytes, as where an exit goes, is counted from there.
//!
//! A region is entered at one word, through a gate that asks for the marks of all runs that its pages belong to. Shut, it leads
//! to the gate of the page's quick unit for that word, which asks for that page alone. So a vCPU whose tables lead elsewhere for
//! one of the pages runs the quick unit, as if there were no region.
//!
//! It is not among the entries of its pages: whoever asks the cache for an address gets the quick unit. Links and lookup tables
//! lead to the region's gate.
//!
//! Each of its pages has it in a list, and it goes before anything about one of them changes: before that is dropped, falls
//! asleep, or comes to another run. All that does so has the cache's lock, and calls [`Inner::cut_regions`] first.

use alloc::boxed::Box;
use alloc::vec::Vec;

use image::{GRAIN, REGION_PAGES};
use unit::Words;

use crate::area::Entry;
use crate::x86::{REGION_FRONT, region_gate};
use crate::{
    Addresses, Cache, Frees, Image, Inner, Key, Moment, NONE, PAGE, PlaceError, Placed, Ready,
    Retired, Stands, State, UnitId, Why, Written, entry_offset, level, slots_of,
};

/// What a unit has that is a region.
pub(crate) struct Region {
    /// Its pages. The unit has the key of the first one.
    pages: Box<[Key]>,
    /// Where it is entered, in the first page, and its gate.
    pub(crate) pc: u64,
    gate: u32,
}

impl Region {
    /// What one takes in all.
    pub(crate) const KEPT: usize =
        size_of::<Region>() + REGION_PAGES * (size_of::<Key>() + size_of::<u32>());

    /// The address of its first page.
    pub(crate) fn va_page(&self) -> u64 {
        self.pc & !(PAGE - 1)
    }

    /// The page that a word is in, and the word's address.
    pub(crate) fn place_of(&self, word: u32) -> Option<(Key, u64)> {
        let key = self.pages.get((word / WORDS) as usize)?;
        Some((*key, key.pc(word % WORDS)))
    }
}

/// How many a page has.
const WORDS: u32 = PAGE as u32 / 4;

/// A region that has been cut, for which nobody waits yet.
pub(crate) struct Cut {
    slot: u32,
    /// Its pages, with the largest mapping that each was found by.
    pages: Vec<(Key, Option<u8>)>,
}

impl Cache {
    /// Places a unit that has words of all these pages, and is entered in the first one. `since`: a time before the first word of
    /// any of them was read, to be compared with what it was made from.
    ///
    /// Each of the pages has to be awake, of the same context and at an address of its own, and there has to be a unit for the word
    /// where it is entered. If not, or if there are no marks, it is [refused](PlaceError::Alone), and may be placed another time. It
    /// takes the place of a region that is entered at the same word.
    ///
    /// No vCPU gets a mark. The one that places it need not have walked to any of these pages.
    pub fn place_region(
        &self,
        pages: &[Key],
        since: Moment,
        image: &Image,
        addresses: &dyn Addresses,
    ) -> Result<UnitId, PlaceError> {
        let Some(key) = pages.first() else {
            return Err(PlaceError::Alone);
        };
        // A page of the same address in another frame is another program's, or was there before: nobody has both.
        let is_other = |at: usize| {
            pages[..at]
                .iter()
                .all(|key| key.va_page != pages[at].va_page)
        };
        if !(0..pages.len()).all(|at| pages[at].ctx == key.ctx && is_other(at)) {
            return Err(PlaceError::Alone);
        }
        // So it has a few as well.
        if self.runs.is_none() || image.pages() != pages.len() {
            return Err(PlaceError::Alone);
        }
        let ready = Ready::region(image).ok_or(PlaceError::Full(0))?;
        let len = ready.len;
        let level = level(key.ctx);
        let is_overtaken = |inner: &Inner| {
            pages.iter().any(|key| {
                inner.changed.contains_key(&key.frame) || inner.recent.overtook(key, since)
            })
        };
        let mut frees = Frees::new();
        let (written, mut inner) = loop {
            // Without the lock, as for any unit.
            if let Some(room) = self.spaces[level].take(ready.len, Some(key)) {
                let gates = addresses.gates(key.ctx).ok_or(PlaceError::OutOfReach)?;
                let written = self.fill(key, &ready, room.behind(REGION_FRONT), addresses);
                let room = written.ok_or(PlaceError::OutOfReach)?;
                let written = Written {
                    room,
                    gates: Some(gates),
                    front: None,
                };
                break (written, self.inner.lock());
            }
            let mut inner = self.inner.lock();
            if is_overtaken(&inner) {
                return Err(PlaceError::Overtaken);
            }
            self.free_more(&mut inner, &mut frees, ready.len)?;
        };
        if is_overtaken(&inner) {
            return Err(PlaceError::Overtaken);
        }
        self.free_some(&mut inner, &mut frees);
        while inner.noted() + ready.kept > inner.most_notes {
            self.free_more(&mut inner, &mut frees, 0)?;
        }
        let word = image.entries().next().map(|word| word as u16);
        let placed = inner.place_region(pages, ready, written);
        if let (Ok(_), Some(word)) = (&placed, word) {
            inner.end_at(key.frame, word, false);
        }
        if placed.is_ok() {
            inner.code[level].space.let_go(Some((key, len)));
        }
        self.retire_regions(&mut inner);
        placed
    }

    /// Whether a region is entered at a word of a page. It is as good as it can be for whoever has its pages, and others run the
    /// quick unit: whoever comes to that as one of them has no reason to make another. The two would take turns for ever.
    #[must_use]
    pub fn has_region(&self, key: &Key, word: u32) -> bool {
        self.inner.lock().region_at(key, key.pc(word)).is_some()
    }

    /// Whether a unit starts at a word of a page: a region can be entered there.
    #[must_use]
    pub fn is_start(&self, key: &Key, word: u32) -> bool {
        self.inner.lock().start(key, word).is_some()
    }

    /// Has the units of a page end in front of a word from now on, in the middle of a loop too, so that whoever comes there comes by a link: a
    /// region is to be entered there. Those that go on through it go, and others are made as vCPUs come. False: it is so already.
    pub fn split_at(&self, key: &Key, word: u16) -> bool {
        let mut inner = self.inner.lock();
        if !inner.pages.contains_key(key) {
            return false;
        }
        if !inner.end_at(key.frame, word, true) {
            return false;
        }
        let slots = inner.pages.get(key).map(|page| slots_of(&page.starts));
        let mut slots = slots.unwrap_or_default();
        slots.retain(|&slot| inner.placed.of(slot).notes().source.uses(word.into()));
        if !slots.is_empty() {
            inner.remember(key);
            self.cut(&mut inner, *key, Some(&slots), Why::Split);
        }
        true
    }

    /// Adds to `to` the words of a frame that its units are to [end in front of](Cache::split_at): those as well where a region was placed. So
    /// a unit made since then, for the file too, doesn't go past the region or round a loop beside it.
    pub fn splits(&self, frame: u64, to: &mut Words) {
        if self.not_split.has(frame) {
            return;
        }
        if let Some(words) = self.inner.lock().splits.get(&frame) {
            words.iter().for_each(|its| to.add(its.0.into()));
        }
    }

    /// Whether the units of a frame were [split](Cache::split_at) in front of a word: none goes past it, or round a loop from there to there.
    #[must_use]
    pub fn is_split(&self, frame: u64, word: u16) -> bool {
        !self.not_split.has(frame) && {
            let inner = self.inner.lock();
            let words = inner.splits.get(&frame);
            words.is_some_and(|words| words.binary_search(&(word, true)).is_ok())
        }
    }

    /// Has the memory of regions that were cut wait until no vCPU is in them, and has whoever drops one of their pages
    /// from now on wait for that as well.
    pub(crate) fn retire_regions(&self, inner: &mut Inner) {
        if inner.cut_regions.is_empty() {
            return;
        }
        let moment = self.moments.next();
        for Cut { slot, pages } in core::mem::take(&mut inner.cut_regions) {
            // One of them has the memory.
            let mut first = slot;
            for (key, wide) in pages {
                inner.places.parts.add(key.va_page);
                let slot = core::mem::replace(&mut first, NONE);
                inner
                    .retired
                    .push_back((moment, Retired::Units(key, slot, wide)));
            }
        }
    }
}

impl Inner {
    /// See [`Cache::place_region`].
    fn place_region(
        &mut self,
        pages: &[Key],
        ready: Ready<'_>,
        Written { room, gates, .. }: Written<'_>,
    ) -> Result<UnitId, PlaceError> {
        let Ready {
            view,
            stubs,
            len,
            notes,
            kept,
            #[cfg(feature = "checks")]
            image,
        } = ready;
        let (first, level) = (pages[0], level(pages[0].ctx));
        let mut entries = view.entries();
        let (Some(entry), None) = (entries.next(), entries.next()) else {
            return Err(PlaceError::Alone);
        };
        if entry.host != 0 || entry.word >= WORDS {
            return Err(PlaceError::Alone);
        }
        let pc = first.pc(entry.word);
        let mut numbers = Vec::with_capacity(pages.len());
        for key in pages {
            let page = self.pages.get(key).filter(|page| !page.asleep);
            numbers.push(page.and_then(|page| page.number).ok_or(PlaceError::Alone)?);
        }
        let run = numbers[0];
        numbers.sort_unstable();
        numbers.dedup();
        let quick = self.start(&first, entry.word).ok_or(PlaceError::Alone)?;
        let record = self.pages.get(&first).map(|page| page.code);
        let record = record.ok_or(PlaceError::Alone)?;
        let before = self.region_at(&first, pc);
        let shut = self.way_to(&first, quick).ok_or(PlaceError::Full(0))?;
        let slot = self.placed.next().ok_or(PlaceError::Full(0))?;
        let marks = gates.map_or(0, |gates| gates.marks);
        numbers.iter_mut().for_each(|number| *number += marks);
        let at = room.keep();
        let area = &mut self.code[level].area;
        let code = region_gate(area.run(at), &numbers, shut);
        let gate = at - code.len() as u32;
        area.copy(gate, &code);
        self.fresh.wrote();
        self.gates[level] = gates;
        self.units += 1;
        self.notes += kept;
        self.count_parts(&notes);
        let state = State::of(record, stubs, Stands::Yes);
        let region = Region {
            pages: pages.into(),
            pc,
            gate,
        };
        let placed = Placed::new(
            first,
            (at, view.code.len() as u32),
            notes,
            Some(Box::new(region)),
            #[cfg(feature = "checks")]
            image,
        );
        let memory = at - REGION_FRONT;
        self.placed
            .put(slot, memory..memory + len, Some(run), (placed, state));
        for key in pages {
            if let Some(page) = self.pages.get_mut(key) {
                page.regions.push(slot);
            }
        }
        self.lead_to_region(slot, &first, entry.word);
        if let Some(before) = before {
            let mut links = self.linked_to(before);
            while let Some(exit) = self.next_linked(&mut links) {
                self.link_to_region(level, exit, slot);
            }
            self.cut_region(before);
        }
        Ok(UnitId {
            slot,
            generation: self.placed.generation(slot),
        })
    }

    /// Has all that leads to the quick units at the word lead to the region: links, those of its own page as well, and the
    /// lookup tables' entries.
    fn lead_to_region(&mut self, region: u32, key: &Key, word: u32) {
        let (level, pc) = (level(key.ctx), key.pc(word));
        let quick: Vec<u32> = self.entered_at(key, word).map(|(slot, _)| slot).collect();
        for slot in quick {
            self.placed[slot].set_region(true);
            let mut links = self.linked_to(slot);
            while let Some(exit) = self.next_linked(&mut links) {
                if self.exit(level, exit).is_some_and(|(.., to)| to == pc) {
                    // The way there was one before, so it is in reach, as all that is in one area.
                    self.link_to_region(level, exit, region);
                }
            }
        }
        let host = self.way_to_region(region);
        for (place, _) in self.table_places(key, pc) {
            let area = &mut self.tables[level].area;
            if area.entry(place).pc == pc && area.entry(place).host != 0 {
                area.store_entry(place, Entry { pc, host });
            }
        }
    }

    /// Where an address may be in the lookup tables of a page's context, and what stands there when nothing does.
    pub(crate) fn table_places(
        &self,
        key: &Key,
        pc: u64,
    ) -> impl Iterator<Item = (u32, Entry)> + use<> {
        let level = level(key.ctx);
        let table = self.lookups.iter().find(|lookup| lookup.ctx == key.ctx);
        let mask = u64::from(self.table_len - size_of::<Entry>() as u32);
        let places = table.map(|&crate::Lookup { at, .. }| {
            let first = entry_offset(pc, mask);
            let second = self.second_place((level, at), pc);
            [
                Some((at + first, Entry::empty(first))),
                second.map(|second| (second, Entry::empty(second - at - self.table_len))),
            ]
        });
        places.into_iter().flatten().flatten()
    }

    /// The address of a region's gate.
    pub(crate) fn way_to_region(&self, slot: u32) -> u64 {
        let unit = self.placed.of(slot);
        let gate = unit.region().map_or(unit.at, |region| region.gate);
        self.code[level(unit.ctx)].area.run(gate)
    }

    /// Has an exit go to a region by its gate. False if that is out of reach.
    pub(crate) fn link_to_region(&mut self, level: usize, exit: u32, region: u32) -> bool {
        let to = self.way_to_region(region);
        let at = crate::links::displacement_of(&self.code[level].area, exit);
        let Some(distance) = crate::x86::displacement(self.code[level].area.run(at), to) else {
            return false;
        };
        self.add_link(level, exit, region, false, false);
        self.code[level].area.store(at, distance);
        true
    }

    /// The region that is entered at an address of a page.
    pub(crate) fn region_at(&self, key: &Key, pc: u64) -> Option<u32> {
        let regions = &self.pages.get(key)?.regions;
        let is_there = |&slot: &u32| {
            let unit = self.placed.of(slot);
            unit.key() == *key && unit.region().is_some_and(|region| region.pc == pc)
        };
        regions.iter().copied().find(is_there)
    }

    /// Makes all regions of a page impossible to reach. Whoever calls this is about to change something about the page, and has
    /// them [wait](Cache::retire_regions) afterwards.
    pub(crate) fn cut_regions(&mut self, key: &Key) {
        while let Some(slot) = self
            .pages
            .get(key)
            .and_then(|page| page.regions.last().copied())
        {
            self.cut_region(slot);
        }
    }

    /// Has the units that are made of a frame from now on end in front of a word. `is_all`: the older ones that don't go now. False: all is so
    /// already.
    fn end_at(&mut self, frame: u64, word: u16, is_all: bool) -> bool {
        if self.splits.len() >= self.most_remembered() {
            self.splits.clear();
        }
        let words = self.splits.get_or_insert_with(frame, Vec::new);
        match words.binary_search_by_key(&word, |its| its.0) {
            Ok(at) => {
                !words[at].1 && {
                    words[at].1 = is_all;
                    is_all
                }
            }
            Err(at) => {
                words.insert(at, (word, is_all));
                true
            }
        }
    }

    /// Whether a page has units but those in these slots, which are in order.
    pub(crate) fn has_others(&self, key: &Key, slots: &[u32]) -> bool {
        let page = self.pages.get(key);
        page.is_some_and(|page| {
            let mut starts = page.starts.iter();
            starts.any(|start| slots.binary_search(&start.slot).is_err())
        })
    }

    /// The same for those regions alone that are entered where one of the page's units is.
    pub(crate) fn cut_regions_at(&mut self, key: &Key, unit: u32) {
        let regions = self.pages.get(key).map(|page| page.regions.clone());
        for region in regions.unwrap_or_default() {
            let its = self.placed.of(region);
            let pc = its.region().map(|region| region.pc);
            if its.key() == *key && pc.is_some_and(|pc| self.host_at(unit, pc).is_some()) {
                self.cut_region(region);
            }
        }
    }

    /// The regions of a page that were made from some of its words, by the first and the one behind the last of those that lie in a row.
    pub(crate) fn regions_with(&self, key: &Key, are: impl Fn((u32, u32)) -> bool) -> Vec<u32> {
        let regions = self.pages.get(key).map_or(&[][..], |page| &page.regions);
        let has = |&slot: &u32| {
            let unit = self.placed.of(slot);
            let pages = unit.region().map_or(&[][..], |region| &region.pages);
            let first = pages.iter().position(|page| page == key);
            let first = first.unwrap_or_default() as u32 * WORDS;
            let its = first..first + WORDS;
            unit.notes().source.ranges().any(|(start, end)| {
                let (start, end) = (start.max(its.start), end.min(its.end));
                start < end && are((start - first, end - first))
            })
        };
        regions.iter().copied().filter(has).collect()
    }

    /// Whether a region was made from what is there now. `room` and `read` as [`Cache::drop_lines`] has them.
    pub(crate) fn is_region_still(
        &self,
        slot: u32,
        room: &mut Vec<u32>,
        mut read: impl FnMut(u64, &mut [u32]) -> bool,
    ) -> bool {
        let unit = self.placed.of(slot);
        let Some(region) = unit.region() else {
            return false;
        };
        unit.notes().source.is_still(room, |start, mut words| {
            let mut from = start;
            // Words in a row may go on in the next page, which is somewhere else.
            while !words.is_empty() {
                let Some(key) = region.pages.get((from / WORDS) as usize) else {
                    return false;
                };
                let in_page = (WORDS - from % WORDS) as usize;
                let (its, rest) = words.split_at_mut(in_page.min(words.len()));
                if !read(key.at(from % WORDS), its) {
                    return false;
                }
                from += its.len() as u32;
                words = rest;
            }
            true
        })
    }

    pub(crate) fn cut_region(&mut self, slot: u32) {
        let unit = self.placed.of(slot);
        let level = level(unit.ctx);
        let Some(region) = unit.region() else {
            unreachable!("a page has a unit in its list of regions that is none");
        };
        let (first, pc, keys) = (unit.key(), region.pc, region.pages.clone());
        let host = self.way_to_region(slot);
        self.cut_links(level, slot, None);
        for exit in self.exits_of(slot) {
            self.unlink(level, exit);
        }
        for (place, empty) in self.table_places(&first, pc) {
            self.tables[level].area.clear_entry(place, host, empty);
        }
        let mut pages = Vec::with_capacity(keys.len());
        for key in &keys {
            if let Some(page) = self.pages.get_mut(key) {
                page.regions.retain(|&other| other != slot);
                pages.push((*key, page.wide));
            }
        }
        // What the units of the page say of regions is true or is found out to be not.
        if let Some(page) = self.pages.get(&first)
            && page.regions.is_empty()
        {
            for slot in slots_of(&page.starts) {
                self.placed[slot].set_region(false);
            }
        }
        self.placed[slot].go(NONE);
        let (len, notes) = (self.memory_of(slot).1, self.placed.of(slot).kept());
        self.unfreed[level] += len.next_multiple_of(GRAIN) + self.guess_bytes(slot);
        self.unfreed_notes += notes;
        self.cut_regions.push(Cut { slot, pages });
    }

    /// Whether an exit's or an entry's way is the gate of a region that is entered there.
    #[cfg(feature = "checks")]
    pub(crate) fn is_way_to_region(&self, slot: u32, pc: u64, host: u64) -> bool {
        let region = self.placed.of(slot).region();
        region.is_some_and(|region| region.pc == pc) && self.way_to_region(slot) == host
    }

    /// Whether a region's gate is as it has to be now.
    #[cfg(feature = "checks")]
    pub(crate) fn is_gate_right(&self, slot: u32) -> Option<bool> {
        let unit = self.placed.of(slot);
        let level = level(unit.ctx);
        let (region, area) = (unit.region()?, &self.code[level].area);
        let mut marks = Vec::new();
        for key in &region.pages {
            marks.push(self.gates[level]?.marks + self.pages.get(key)?.number?);
        }
        marks.sort_unstable();
        marks.dedup();
        let page = self.pages.get(&unit.key())?;
        let word = ((region.pc - unit.va_page()) / 4) as u32;
        let is_right = |start: &crate::Start| {
            let Err(crate::Gate(gate)) = start.way() else {
                return false;
            };
            let code = region_gate(area.run(unit.at), &marks, area.run(gate));
            region.gate == unit.at - code.len() as u32
                && area.bytes(region.gate, code.len()) == code
        };
        Some(page.starts.entries().of(word).any(is_right))
    }
}
