//! What one run made of a page, as one unit for the next: its code lies together, its branches go straight to its other
//! parts, and it is found, checked and placed at once.

use alloc::vec;
use alloc::vec::Vec;

use unit::{Low, MapId};

use crate::image::{Image, Parts, View, Way, way};
use crate::maps::Homes;
use crate::reader::pair;
use crate::side::Packer;
use crate::source::Words;
use crate::{GRAIN, PAGE};

/// The words of a page.
const WORDS: usize = PAGE as usize / 4;

/// So many bytes of code go into one, or the unit of a page that has more alone. It takes some three times as much memory
/// for a moment.
const MOST: usize = 64 << 10;

/// Adds to `bytes` the units of a page as few ones. Of `images` the last is the newest. One is left out if newer ones
/// have all its entries.
pub fn join(images: &[Image], bytes: &mut Vec<u8>) {
    let mut groups: Vec<Group<'_>> = Vec::new();
    for image in images.iter().rev() {
        let view = image.view();
        let same = || groups.iter().filter(|group| group.is_of(&view));
        if same().any(|group| group.has_all(&view)) {
            continue;
        }
        let len = view.code.len().next_multiple_of(GRAIN as usize);
        let joins = can_join(&view);
        let fits = |group: &&mut Group<'_>| joins && group.code + len <= MOST && group.is_of(&view);
        match groups.iter_mut().find(fits) {
            Some(group) => group.add(image, view),
            None => groups.push(Group::new(image, view)),
        }
    }
    // The newest come last.
    for group in groups.iter().rev() {
        group.write(bytes);
    }
}

/// Whether other code may lie in front of a unit's: what comes before its first row would be taken for the end of that.
fn can_join(view: &View<'_>) -> bool {
    let first = view.notes().side.rows().next();
    view.has_words() && first.is_some_and(|row| row.host == 0)
}

/// Units made from the same page, the newest first.
struct Group<'a> {
    parts: Vec<(&'a Image, View<'a>)>,
    /// The page's words that one of them was made from, at their places.
    words: Vec<u32>,
    used: Words,
    /// Those that one of them has an entry at.
    entries: Words,
    code: usize,
}

impl<'a> Group<'a> {
    fn new(image: &'a Image, view: View<'a>) -> Group<'a> {
        let mut group = Group {
            parts: Vec::new(),
            words: vec![0; WORDS],
            used: Words::of_page(),
            entries: Words::of_page(),
            code: if can_join(&view) { 0 } else { MOST },
        };
        group.add(image, view);
        group
    }

    fn add(&mut self, image: &'a Image, view: View<'a>) {
        for (at, word) in view.words() {
            self.words[at as usize] = word;
            self.used.add(at);
        }
        for entry in view.entries() {
            self.entries.add(entry.word);
        }
        self.code += view.code.len().next_multiple_of(GRAIN as usize);
        self.parts.push((image, view));
    }

    /// Whether they are made from the same words as a unit, as far as they share some.
    fn is_of(&self, view: &View<'_>) -> bool {
        let mut words = view.words();
        words.all(|(at, word)| self.words[at as usize] == word || !self.used.has(at))
    }

    fn has_all(&self, view: &View<'_>) -> bool {
        view.entries().all(|entry| self.entries.has(entry.word))
    }

    fn write(&self, bytes: &mut Vec<u8>) {
        if self.parts.iter().all(|(_, view)| view.has_words()) {
            self.write_joined(bytes);
        } else {
            for (image, _) in self.parts.iter().rev() {
                bytes.extend(image.bytes());
            }
        }
    }

    /// Adds the one unit.
    fn write_joined(&self, bytes: &mut Vec<u8>) {
        const NOWHERE: u32 = u32::MAX;
        // As they were made, so that what ran together lies together.
        let parts = || self.parts.iter().rev().map(|(_, view)| view);
        let mut hosts = vec![NOWHERE; WORDS];
        let (mut base, mut count) = (0, 0);
        for view in parts() {
            for entry in view.entries() {
                // Of two for a word, the one that comes later is newer.
                hosts[entry.word as usize] = base + entry.host;
            }
            base += (view.code.len() as u32).next_multiple_of(GRAIN);
            count += view.notes().side.count();
        }

        let mut code = Vec::with_capacity(base as usize);
        let mut rows = Packer::new(count);
        let (mut maps, mut ids) = (Vec::new(), Vec::new());
        let (mut exits, mut relocs) = (Vec::new(), Vec::new());
        let mut low = Vec::new();
        let mut kept = Words::of_page();
        for view in parts() {
            let grains = code.len().next_multiple_of(GRAIN as usize);
            // `int3`: nothing goes there.
            code.resize(grains, 0xcc);
            let base = grains as u32;
            code.extend(view.code);
            let notes = view.notes();
            ids.clear();
            ids.extend(notes.maps.all().map(|map| id_of(&mut maps, map)));
            rows.append(notes.side, base, &ids);
            low.extend(notes.low.all().map(|low| Low {
                first: base + low.first,
                last: base + low.last,
                ..low
            }));
            notes.source.kept().for_each(|word| kept.add(word));
            for way_out in view.exits() {
                let host = base + way_out.host;
                let to = usize::try_from(way_out.word).ok();
                match to.and_then(|to| hosts.get(to)) {
                    None | Some(&NOWHERE) => exits.push(way(Way { host, ..way_out })),
                    Some(to) => {
                        let distance = to.wrapping_sub(host + 5);
                        code[host as usize + 1..][..4].copy_from_slice(&distance.to_le_bytes());
                    }
                }
            }
            relocs.extend(view.relocs_moved(base));
        }
        let there = (0..).zip(&hosts).filter(|(_, host)| **host != NOWHERE);
        let entries: Vec<_> = there.map(|(word, &host)| pair(word, host)).collect();
        let unit = Parts {
            used: &self.used.ranges(),
            kept: &kept,
            words: &self.words,
            rows,
            maps: &maps,
            low: &low,
            entries: &entries,
            exits: &exits,
            relocs: &relocs,
            code: &code,
        };
        unit.write(bytes, false);
    }
}

/// The number of a register map. Units made one after the other often have the same.
fn id_of(maps: &mut Vec<Homes>, map: Homes) -> MapId {
    /// So many are looked at.
    const LAST: usize = 32;
    let first = maps.len().saturating_sub(LAST);
    let found = maps[first..].iter().rposition(|its| *its == map);
    let index = found.map_or(maps.len(), |at| first + at);
    if found.is_none() {
        maps.push(map);
    }
    // 0 is the plan.
    MapId(index as u16 + 1)
}

#[cfg(test)]
mod tests {
    use crate::source::is_read_again;
    use alloc::collections::BTreeMap;
    use alloc::sync::Arc;

    use unit::{CALL, EntryPoint, Exit, FlagsAt, Home, JMP, RegisterMap, Reloc, Row, Stub, Unit};

    use super::*;

    struct Random(u32);

    impl Random {
        fn below(&mut self, n: u32) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            (self.0 >> 8) % n
        }
    }

    const NEAR: u32 = 40;

    /// A unit of the page's first words, with rows of 8 bytes: some are exits, and some have a relocation.
    fn unit(random: &mut Random) -> Unit {
        let first = random.below(NEAR);
        let count = 1 + random.below(12);
        let map = |n: u32| RegisterMap {
            x: core::array::from_fn(|at| {
                if at as u32 == n {
                    Home::Reg(3)
                } else {
                    Home::Slot
                }
            }),
            v: [Home::Slot; 32],
        };
        let maps = [random.below(4), random.below(4) + 4].map(map).to_vec();
        let mut unit = Unit {
            used: core::iter::once(first..first + count).collect(),
            maps,
            ..Unit::default()
        };
        for n in 0..count {
            let host = n * 8;
            let mut code = [random.below(256) as u8; 8];
            match random.below(4) {
                0 => {
                    code[3] = [JMP, CALL][random.below(2) as usize];
                    code[4..].fill(0);
                    let word = i64::from(random.below(3 * NEAR)) - i64::from(NEAR);
                    let (host, target) = (host + 3, word * 4);
                    unit.exits.push(Exit { host, target });
                }
                1 => unit.relocs.push(Reloc::Stub {
                    at: host + 2,
                    id: Stub::Op(n as u16),
                }),
                2 => unit.relocs.push(Reloc::GuestPc {
                    at: host,
                    add: n.into(),
                }),
                _ => {}
            }
            unit.code.extend(code);
            unit.side.push(Row {
                host,
                word: first + n,
                len: 1,
                flags: [FlagsAt::Saved, FlagsAt::Borrow][random.below(2) as usize],
                map: [MapId::PLAN, MapId(1), MapId(2)][random.below(3) as usize],
                commit: random.below(9) as u16,
                enter: random.below(2) == 0,
            });
        }
        // The first, and perhaps others.
        unit.entries = (0..count)
            .filter(|&n| n == 0 || random.below(4) == 0)
            .map(|n| EntryPoint {
                word: first + n,
                host: n * 8,
            })
            .collect();
        unit
    }

    fn joined(images: &[Image]) -> Vec<Image> {
        let mut bytes = Vec::new();
        join(images, &mut bytes);
        Image::all_of(&Arc::new(bytes), 0).collect()
    }

    /// Whether the code of `part`, a unit, is at `base` of one it went into.
    fn is_at(part: &Unit, base: u32, one: &Unit) -> bool {
        let map = |unit: &Unit, row: &Row| row.map.index().map(|index| unit.maps[index].clone());
        let rows = part.side.iter().all(|row| {
            let there = one.side.iter().find(|its| its.host == base + row.host);
            there.is_some_and(|there| {
                let same = Row {
                    host: row.host,
                    map: row.map,
                    ..*there
                };
                same == *row && map(one, there) == map(part, row)
            })
        });
        let relocs = part.relocs.iter().all(|reloc| {
            let there = match *reloc {
                Reloc::Stub { at, id } => Reloc::Stub { at: base + at, id },
                Reloc::GuestPc { at, add } => Reloc::GuestPc { at: base + at, add },
                _ => return false,
            };
            one.relocs.contains(&there)
        });
        let mut code = one.code[base as usize..][..part.code.len()].to_vec();
        let exits = part.exits.iter().all(|exit| {
            let host = base + exit.host;
            let entry = one
                .entries
                .iter()
                .find(|entry| i64::from(entry.word) * 4 == exit.target);
            let displacement = &mut code[exit.host as usize + 1..][..4];
            let to = u32::from_le_bytes(displacement.try_into().unwrap());
            displacement.fill(0);
            let out = one.exits.iter().find(|out| out.host == host);
            match entry {
                Some(entry) => out.is_none() && (host + 5).wrapping_add(to) == entry.host,
                _ => out.is_some_and(|out| *out == Exit { host, ..*exit }),
            }
        });
        rows && relocs && exits && code == part.code
    }

    #[test]
    fn units_of_a_page_are_one_with_the_newest_at_each_entry_and_straight_ways_between_them() {
        let words = (0..2 * NEAR).map(|word: u32| word.wrapping_mul(0x9e37_79b9));
        let words: Vec<u32> = words.collect();
        let mut random = Random(0x9e37_79b9);
        for _ in 0..400 {
            let units: Vec<Unit> = (0..1 + random.below(20))
                .map(|_| unit(&mut random))
                .collect();
            let images: Vec<_> = units
                .iter()
                .map(|unit| Image::new(unit, &words).unwrap())
                .collect();
            let all = joined(&images);
            assert_eq!(all.len(), 1);
            assert!(all[0].is_of(&words) && !all[0].view().has_words());
            let one = all[0].unit().unwrap();
            let mut newest = BTreeMap::new();
            for unit in &units {
                newest.extend(
                    unit.entries
                        .iter()
                        .map(|entry| (entry.word, (unit, entry.host))),
                );
            }
            assert!(
                one.entries
                    .iter()
                    .map(|entry| entry.word)
                    .eq(newest.keys().copied())
            );
            for entry in &one.entries {
                let (part, host) = newest[&entry.word];
                assert!(is_at(part, entry.host - host, &one));
            }
            // What is done by hand is done by these, so none is missing and none is another's.
            let of = |image: &Image, word| image.view().notes().source.word(word);
            let is_there = |unit: &Unit| {
                let mut entries = unit.entries.iter();
                entries.any(|entry| core::ptr::eq(newest[&entry.word].0, unit))
            };
            let parts = units.iter().zip(&images);
            let parts: Vec<_> = parts.filter(|(unit, _)| is_there(unit)).collect();
            for word in 0..2 * NEAR {
                let used = parts.iter().any(|(unit, _)| unit.uses(word));
                assert_eq!(one.uses(word), used);
                assert!(!newest.contains_key(&word) || one.uses(word));
                let its = of(&all[0], word);
                assert!(its.is_none_or(|its| its == words[word as usize]));
                // But for loads and stores, which are read again.
                let asked = parts
                    .iter()
                    .any(|(_, image)| of(image, word).is_some_and(|word| !is_read_again(word)));
                assert!(!asked || its.is_some());
            }
            // It takes no more than the units did, but for the digest that a few words do without.
            let len = |images: &[Image]| {
                images
                    .iter()
                    .map(|image| image.bytes().len())
                    .sum::<usize>()
            };
            assert!(
                len(&all) <= len(&images) + 40,
                "{} of {}",
                len(&all),
                len(&images)
            );
        }
    }

    #[test]
    fn what_can_not_be_one_stays_apart_with_the_newest_last() {
        let words = [1; 64];
        let mut other = words;
        other[0] = 2;
        let mut random = Random(1);
        let mut at = |word: u32, len: usize| {
            let mut unit = unit(&mut random);
            unit.used = core::iter::once(word..word + 1).collect();
            unit.side.truncate(1);
            unit.side[0].word = word;
            unit.entries = vec![EntryPoint { word, host: 0 }];
            unit.code.resize(len.max(unit.code.len()), 0x90);
            unit
        };
        let entries = |all: &[Image]| -> Vec<Vec<u32>> {
            all.iter().map(|image| image.entries().collect()).collect()
        };
        let image = |unit: &Unit, words| Image::new(unit, words).unwrap();
        // From other words of a page of the same digest.
        let (a, b, c) = (at(0, 0), at(0, 0), at(1, 0));
        let all = joined(&[image(&a, &words), image(&b, &other), image(&c, &words)]);
        assert_eq!(entries(&all), [vec![0], vec![0, 1]]);
        assert!(all[0].is_of(&words) && all[1].is_of(&other));
        // One that is replaced is not there, but if others were made from the words of now.
        let all = joined(&[image(&a, &words), image(&c, &words), image(&b, &words)]);
        assert_eq!(entries(&all), [[0, 1]]);
        // Too large.
        let large = [2, 3, 4].map(|word| image(&at(word, MOST / 2), &words));
        assert_eq!(entries(&joined(&large)), [vec![2], vec![3, 4]]);
        // Code in front of the first row would be taken for the end of what comes before.
        let mut odd = at(5, 64);
        odd.side[0].host = 8;
        let all = joined(&[image(&c, &words), image(&odd, &words), image(&a, &words)]);
        assert_eq!(entries(&all), [vec![5], vec![0, 1]]);
        // Whoever goes on in one is not kept out for what another one counts on.
        let [d, e] = [6, 7].map(|word| Unit {
            low: vec![Low {
                first: 0,
                last: 63,
                register: word as u8,
                from_64: true,
            }],
            ..at(word, 64)
        });
        let four = [&c, &d, &a, &e].map(|unit| image(unit, &words));
        let one = joined(&four);
        assert_eq!(entries(&one), [[0, 1, 6, 7]]);
        for entry in one[0].view().entries() {
            let low = one[0].view().notes().low.at(entry.host);
            let expected = if entry.word < 6 { 0 } else { 1 << entry.word };
            assert_eq!(low, [0, expected]);
        }
        // What has no words any more is as it was.
        let again = joined(&all);
        assert!(
            again
                .iter()
                .map(Image::bytes)
                .eq(all.iter().map(Image::bytes))
        );
    }
}
