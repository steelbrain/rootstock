//! What a cache keeps about its memory, compared with what lies there: for tests that have it full for long.
//!
//! No thread may be in a call of the cache meanwhile, as whoever writes a unit has room that is in no book yet. Threads that are in a
//! unit may stay there.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use image::GRAIN;

use crate::area::Entry;
use crate::links::displacement_of;
use crate::moments::{Moment, Moments};
use crate::x86::{EXIT_CALL, EXIT_LINK, Guesses, NO_LINK};
use crate::{Addresses, Block, Cache, Inner, NONE, Old, PAGE_NOTES, Retired, level};

/// Whose a range of an area is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Whose {
    Nobodys,
    /// The unit in this slot, with its stubs and the gate in front of it.
    Unit(u32),
    Gates(u32),
    Guesses(u32),
    Table,
}

impl Whose {
    fn slot(self) -> Option<u32> {
        match self {
            Whose::Unit(slot) | Whose::Gates(slot) | Whose::Guesses(slot) => Some(slot),
            Whose::Nobodys | Whose::Table => None,
        }
    }
}

/// All ranges of an area, one behind the other: where each begins, where it ends, and whose it is.
struct Map(Vec<(u32, u32, Whose)>);

impl Map {
    /// Every byte has to be somebody's or free, and no byte twice.
    fn new(mut all: Vec<(u32, u32, Whose)>, len: u32, what: &str) -> Map {
        all.sort_unstable_by_key(|&(at, ..)| at);
        let mut end = 0;
        for &(at, its_end, whose) in &all {
            assert_eq!(
                at, end,
                "{what}: {whose:?} begins at {at:#x}, and what is before it ends at {end:#x}"
            );
            end = its_end;
        }
        assert_eq!(end, len / GRAIN * GRAIN, "{what}: the end is nobody's");
        Map(all)
    }

    fn at(&self, at: u32) -> Whose {
        let behind = self.0.partition_point(|&(begins, ..)| begins <= at);
        let (_, end, whose) = self.0[behind - 1];
        assert!(at < end, "{at:#x} is outside of the area");
        whose
    }
}

/// A range of `len` bytes, which takes whole grains.
fn range(at: u32, len: u32, whose: Whose) -> (u32, u32, Whose) {
    (at, at + len.next_multiple_of(GRAIN), whose)
}

impl Cache {
    /// Panics unless the free ranges and what there is are all of the memory, each byte once, nothing leads to room that was given back,
    /// and the counts are those of what there is. With the feature `checks` each unit's bytes are what was placed, too.
    pub(crate) fn assert_books(&self, addresses: &dyn Addresses) {
        let inner = self.inner.lock();
        let retired = inner.retired_units();
        for level in [0, 1] {
            let map = inner.map_of_code(level);
            inner.assert_ways(level, &map, &retired, &self.moments);
            inner.assert_entries(level, &map);
            inner.assert_unfreed(level, &retired);
            inner.assert_tables(level);
        }
        inner.assert_lists();
        inner.assert_numbers();
        inner.assert_links();
        drop(inner);
        #[cfg(feature = "checks")]
        assert_eq!(self.look_over_all(addresses), None);
        #[cfg(not(feature = "checks"))]
        let _: &dyn Addresses = addresses;
    }

    /// The bytes of code that somebody may still be in.
    pub(crate) fn waits_to_be_freed(&self) -> u32 {
        self.inner.lock().unfreed.iter().sum()
    }
}

impl Inner {
    fn units_there(&self) -> impl Iterator<Item = u32> {
        (0..self.placed.len() as u32).filter(|&slot| self.placed.get(slot).is_some())
    }

    /// The units that went and are still there, with the moments they wait for.
    fn retired_units(&self) -> BTreeMap<u32, Moment> {
        let mut all = BTreeMap::new();
        for (moment, retired) in self.retired.iter() {
            let Retired::Units(_, first, _) = retired else {
                continue;
            };
            let mut slot = *first;
            while slot != NONE {
                let before = all.insert(slot, *moment);
                assert_eq!(before, None, "slot {slot} waits twice");
                slot = self.placed[slot].next();
            }
        }
        for slot in self.units_there() {
            let waits = all.contains_key(&slot);
            let live = self.placed[slot].is_live();
            assert_ne!(live, waits, "slot {slot} is live, or waits to be freed");
        }
        all
    }

    fn map_of_code(&self, level: usize) -> Map {
        let free = self.code[level].space.ranges();
        let mut all: Vec<_> = free
            .into_iter()
            .map(|(at, len)| range(at, len, Whose::Nobodys))
            .collect();
        for slot in self.units_there() {
            let unit = self.placed.of(slot);
            if crate::level(unit.key().ctx) != level {
                continue;
            }
            let (at, len) = self.memory_of(slot);
            all.push(range(at, len, Whose::Unit(slot)));
            let gates = self.blocks(level, slot);
            all.extend(gates.map(|block| range(block, Block::LEN, Whose::Gates(slot))));
            let guesses = self.blocks_of_sites(slot).into_iter();
            all.extend(guesses.map(|block| range(block, Guesses::LEN, Whose::Guesses(slot))));
        }
        Map::new(all, self.code[level].area.len(), "code")
    }

    /// Links of units that can be found lead to such ones, and a unit that somebody may still be in leads nowhere.
    fn assert_ways(
        &self,
        level: usize,
        map: &Map,
        retired: &BTreeMap<u32, Moment>,
        moments: &Moments,
    ) {
        let area = &self.code[level].area;
        for slot in self.units_there() {
            if crate::level(self.placed.of(slot).key().ctx) != level {
                continue;
            }
            let live = self.placed[slot].is_live();
            if !live && retired.get(&slot).is_some_and(|&at| moments.passed(at)) {
                // Nobody is there.
                continue;
            }
            for exit in self.exits_of(slot) {
                let at = displacement_of(area, exit);
                let to = (at + 4).wrapping_add(area.load(at));
                let whose = map.at(to);
                let is_there = whose.slot().is_some_and(|its| {
                    let can_be_found = self.placed[its].is_live();
                    its == slot || can_be_found
                });
                assert!(
                    live || to == exit - EXIT_CALL,
                    "slot {slot} is gone and leads to {to:#x}"
                );
                assert!(
                    is_there,
                    "slot {slot}, live: {live}, jumps at {at:#x} to {to:#x}: {whose:?}"
                );
            }
        }
    }

    /// Nor does a lookup table, or what vCPUs know, lead to a unit that went.
    fn assert_entries(&self, level: usize, map: &Map) {
        let start = self.code[level].area.start();
        let len = u64::from(self.code[level].area.len());
        let lookups = self
            .lookups
            .iter()
            .filter(|lookup| crate::level(lookup.ctx) == level);
        let entries = lookups.flat_map(|lookup| {
            let len = self.table_len + self.second_of(level);
            let its = (lookup.at..lookup.at + len).step_by(size_of::<Entry>());
            its.map(|at| self.tables[level].area.entry(at))
        });
        for Entry { pc, host } in entries.chain(self.placed.all_known()) {
            // What vCPUs know is of both levels.
            let Some(at) = host.checked_sub(start).filter(|&at| at < len) else {
                continue;
            };
            let whose = map.at(at as u32);
            let is_live = whose.slot().is_some_and(|slot| self.placed[slot].is_live());
            assert!(is_live, "an entry for {pc:#x} leads to {at:#x}: {whose:?}");
        }
    }

    fn assert_unfreed(&self, level: usize, retired: &BTreeMap<u32, Moment>) {
        let its = retired
            .keys()
            .filter(|&&slot| crate::level(self.placed.of(slot).key().ctx) == level);
        let bytes = its.map(|&slot| {
            let gates = self.blocks(level, slot).count() as u32 * Block::LEN;
            let guesses = self.blocks_of_sites(slot).len() as u32 * Guesses::LEN;
            self.memory_of(slot).1.next_multiple_of(GRAIN) + gates + guesses
        });
        assert_eq!(self.unfreed[level], bytes.sum::<u32>(), "what waits");
    }

    fn assert_tables(&self, level: usize) {
        let len = self.table_len + self.second_of(level);
        let free = self.tables[level].space.ranges().into_iter();
        let mut all: Vec<_> = free
            .map(|(at, len)| range(at, len, Whose::Nobodys))
            .collect();
        let its = |lookup: &&crate::Lookup| crate::level(lookup.ctx) == level;
        let used = self.lookups.iter().filter(its);
        all.extend(used.map(|lookup| range(lookup.at, len, Whose::Table)));
        for (_, retired) in self.retired.iter() {
            if let Retired::Table { level: of, at, len } = *retired
                && of == level
            {
                all.push(range(at, len, Whose::Table));
            }
        }
        let _: Map = Map::new(all, self.tables[level].area.len(), "tables");
    }

    /// Every unit that can be found is in its page's list, every page in one by its age, and what all that takes is what was counted.
    fn assert_lists(&self) {
        let mut listed = BTreeSet::new();
        let mut notes = 0;
        for (key, page) in &self.pages {
            notes += page.starts.bytes() + PAGE_NOTES;
            let of = &self.by_age[usize::from(page.asleep)][level(key.ctx)];
            assert_eq!(of.get(&page.age), Some(key), "a page by its age");
            for start in page.starts.iter() {
                let unit = self.placed.get(start.slot).map(|unit| unit.key());
                let live = self.placed[start.slot].is_live();
                assert!(
                    unit == Some(*key) && live,
                    "slot {} in the list of {key:?}, live: {live}, is of {unit:?}",
                    start.slot
                );
                listed.insert(start.slot);
            }
            assert!(page.starts.iter().next().is_some(), "a page without units");
        }
        let ages = self.by_age.iter().flatten().map(BTreeMap::len);
        assert_eq!(ages.sum::<usize>(), self.pages.len(), "pages by their age");
        let mut unfreed = 0;
        for slot in self.units_there() {
            let (is_live, unit) = (self.placed[slot].is_live(), self.placed.of(slot));
            notes += unit.kept();
            unfreed += if is_live { 0 } else { unit.kept() };
            let is_region = unit.region().is_some();
            let is_listed = listed.contains(&slot);
            assert!(
                is_listed == (is_live && !is_region),
                "slot {slot}, live: {is_live}, listed: {is_listed}, region: {is_region}"
            );
        }
        assert_eq!(self.units, self.units_there().count(), "units");
        assert_eq!(self.notes, notes, "bytes of notes");
        assert_eq!(self.unfreed_notes, unfreed, "bytes of notes that wait");
    }

    /// Every number, slot and record that was given to somebody is somebody's still, waits to be given back, or can be had again. There are
    /// so many that one lost now and then is missed by nobody for days.
    fn assert_numbers(&self) {
        assert_eq!(self.compared, [], "lines are compared");
        let waits = |of: fn(&Retired) -> bool| self.retired.iter().filter(|its| of(&its.1)).count();
        if let Some(runs) = &self.runs {
            let left = waits(|its| matches!(its, Retired::Number(_)));
            let its: BTreeSet<_> = self.pages.values().filter_map(|page| page.number).collect();
            assert_eq!(runs.how_many(), its.len(), "runs with pages");
            assert_eq!(runs.taken(), its.len() + left, "numbers of runs");
        }
        let old = self.old.iter().map(|(_, old)| old).chain(&self.replaced);
        let left = old.filter(|old| matches!(old, Old::Page(_))).count();
        let its: BTreeSet<_> = self.pages.values().map(|page| page.code.0).collect();
        assert_eq!(self.records.taken(), its.len() + left, "pages' records");

        let mut free = BTreeSet::new();
        for slot in self.placed.free() {
            assert!(free.insert(slot), "slot {slot} is free twice");
        }
        assert!(self.units_there().all(|slot| !free.contains(&slot)));
        // No generation goes round here, which would leave one out.
        assert_eq!(free.len() + self.units, self.placed.len(), "slots");
        let sites = self.units_there().map(|slot| self.asked(slot).count());
        let taken = sites.sum::<usize>() + self.sites.free();
        assert_eq!(taken, self.sites.len(), "sites that asked");
    }

    /// Each link is that of one exit, and in the list of the unit that it leads to.
    fn assert_links(&self) {
        let all: BTreeMap<_, _> = self.links.all().into_iter().collect();
        let exits: Vec<_> = self
            .units_there()
            .flat_map(|slot| {
                let level = level(self.placed.of(slot).ctx);
                self.exits_of(slot).map(move |exit| (level, exit))
            })
            .filter(|&(level, exit)| self.link_of(level, exit).is_some())
            .collect();
        assert_eq!(exits.len(), all.len(), "linked exits");
        for (level, exit) in exits {
            let number = self.code[level].area.load(exit + EXIT_LINK) & NO_LINK;
            assert_eq!(all[&number].exit, exit, "link {number}");
        }
        let mut listed = 0;
        for slot in self.units_there() {
            for (list, first) in self.linked_to(slot).into_iter().enumerate() {
                let (mut before, mut link) = (NONE, first);
                while link != NONE {
                    let its = all[&link];
                    assert_eq!((its.to(), its.before), (slot, before), "link {link}");
                    assert_eq!(usize::from(its.is_straight()), list, "link {link}");
                    (before, link) = (link, its.after);
                    listed += 1;
                }
            }
        }
        assert_eq!(listed, all.len(), "links in lists");
    }
}
