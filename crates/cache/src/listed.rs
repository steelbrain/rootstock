//! Which entries of a page's units its [list](crate::pages::Starts) has.
//!
//! What the file has of a page is one unit, with the entries of all that any run made of it. Nobody comes to most of these but over the
//! code in front of them, and an entry takes 12 bytes in the list, but 2 or 3 in the [notes](image::entered) of its unit. So of a unit with
//! more than some there is only the first in the list, and each other one from when something is to lead to it: what vCPUs know of
//! addresses, a lookup table or a gate. These are cut by the list ([`Inner::clear_entries`]), so nothing may lead to an entry that isn't there.
//! A link may, straight to the code, as it is cut by the unit's slot.
//!
//! Whoever finds a word nowhere in the list asks the units that have more, by their notes. He is about to make a unit otherwise, which takes
//! some hundred times as long, and most pages have one or two such units.

use alloc::vec::Vec;

use image::entered::Entered;
use unit::Words;

use crate::pages::{Entries, Start};
use crate::placed::Placed;
use crate::{Cache, Found, Inner, Key, UnitId, level};

/// A unit with as many has them all in the list: most have one or two, and they are found there at once.
const FEW: usize = if cfg!(any(test, feature = "orders")) {
    1
} else {
    8
};

/// The first of a unit, with this mark if it has more than are listed, or all.
pub(crate) fn listed(
    slot: u32,
    at: u32,
    entries: Entered<'_>,
    front: Option<u16>,
) -> impl Iterator<Item = Start> {
    let has_more = entries.count() > FEW;
    let first = front.map(u32::from);
    let first = first.or(entries.all().next().map(|entry| entry.word));
    let its = move |word: u32| !has_more || Some(word) == first;
    entries
        .all()
        .filter(move |entry| its(entry.word))
        .map(move |entry| {
            let mut start = Start::new(entry.word, slot, at + entry.host);
            start.has_more = has_more;
            start
        })
}

/// The slots of the units that have more than the list says.
fn with_more(entries: Entries<'_>) -> impl Iterator<Item = u32> {
    let more = entries.all().filter(|start| start.has_more);
    more.map(|start| start.slot)
}

impl Cache {
    /// The code of a word of a page, for whoever is not away, or has the lock.
    pub(crate) fn entry(&self, key: &Key, entries: Entries<'_>, word: u32) -> Option<Found> {
        if let Some(start) = entries.of(word).next() {
            return Some(self.found(key, start));
        }
        with_more(entries).find_map(|slot| {
            // SAFETY: the list has the unit, so whoever frees it waits for this vCPU, or for the lock.
            let unit = unsafe { self.left.unit(slot) }?;
            Some(self.found_in(key, (slot, unit), (word, unit.entries().of(word)?)))
        })
    }

    /// The last entries before a word, the last one first.
    pub(crate) fn entries_before(
        &self,
        key: &Key,
        entries: Entries<'_>,
        word: u32,
    ) -> [Option<Found>; 4] {
        let mut last = entries
            .before(word)
            .map(|start| start.map(|start| self.found(key, start)));
        for slot in with_more(entries) {
            // SAFETY: as in `entry`.
            let Some(unit) = (unsafe { self.left.unit(slot) }) else {
                continue;
            };
            let Some(entry) = unit.entries().before(word) else {
                continue;
            };
            let found = self.found_in(key, (slot, unit), (entry.word, entry.host));
            let is_it = |other: &Found| other.unit == found.unit && other.pc == found.pc;
            if last.iter().flatten().any(is_it) {
                continue;
            }
            let is_later = |other: &Option<Found>| other.is_none_or(|it| it.pc < found.pc);
            if let Some(at) = last.iter().position(is_later) {
                last[at..].rotate_right(1);
                last[at] = Some(found);
            }
        }
        last
    }

    fn found_in(&self, key: &Key, (slot, unit): (u32, &Placed), (word, host): (u32, u32)) -> Found {
        Found {
            unit: UnitId {
                slot,
                generation: self.left.generation(slot),
            },
            pc: key.pc(word),
            host: self.codes[level(key.ctx)].run(unit.at + host),
        }
    }

    /// Adds the words that a page is entered at.
    pub(crate) fn add_entries(&self, entries: Entries<'_>, to: &mut Words) {
        entries.all().for_each(|start| to.add(start.word()));
        for slot in with_more(entries) {
            // SAFETY: as in `entry`.
            if let Some(unit) = unsafe { self.left.unit(slot) } {
                unit.entries().all().for_each(|entry| to.add(entry.word));
            }
        }
    }
}

impl Inner {
    /// The units of a page that are entered at a word, and where the code is in the area: the first is the one that is found.
    pub(crate) fn entered_at(&self, key: &Key, word: u32) -> impl Iterator<Item = (u32, u32)> {
        let page = self.pages.get(key).into_iter();
        page.flat_map(move |page| {
            let entries = page.starts.entries();
            let area = &self.code[level(key.ctx)].area;
            let listed = entries.of(word);
            let listed = listed.map(move |start| (start.slot, crate::code_of(area, start)));
            let more = with_more(entries).filter_map(move |slot| {
                let is_listed = entries.of(word).any(|start| start.slot == slot);
                let unit = self.placed.of(slot);
                let host = unit.entries().of(word).filter(|_| !is_listed)?;
                Some((slot, unit.at + host))
            });
            listed.chain(more)
        })
    }

    /// Where the code of an address of a unit's page is, if the unit is entered there. That of a region is `None`: nobody comes to it but by
    /// its gate, and the page's units have the same address.
    pub(crate) fn host_at(&self, slot: u32, pc: u64) -> Option<u64> {
        let unit = self.placed.of(slot);
        if unit.region().is_some() {
            return None;
        }
        let word = u32::try_from(pc.wrapping_sub(unit.va_page()) / 4).ok()?;
        let host = unit.entries().of(word)?;
        Some(self.code[level(unit.ctx)].area.run(unit.at + host))
    }

    /// Has the list have an entry that something is to lead to.
    pub(crate) fn list(&mut self, key: &Key, slot: u32, pc: u64) {
        let word = (pc.wrapping_sub(key.va_page) / 4) as u32;
        // Nearly always: what has its gate in front of the unit is in the list for as long.
        if self.placed[slot].is_way_to(word) {
            return;
        }
        // Then it has all in the list: the unit says so itself, without a look for its page.
        if self.placed.of(slot).entries().count() <= FEW {
            return;
        }
        let Some(page) = self.pages.get(key) else {
            return;
        };
        let entries = page.starts.entries();
        if entries.of(word).any(|start| start.slot == slot) {
            return;
        }
        let unit = self.placed.of(slot);
        let host = unit.region().is_none().then(|| unit.entries().of(word));
        if let Some(host) = host.flatten() {
            let start = Start::new(word, slot, unit.at + host);
            self.lead_to(key, Vec::from([start]), 0);
        }
    }
}
