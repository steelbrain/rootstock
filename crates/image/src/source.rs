//! The words that units were made from: enough to know them again, and those that someone asks for.
//!
//! Many units are kept that nobody runs for a while, and their words took a fifth of what is kept about one.
//! So of more than a few of them there is a SHA-256 digest alone, which is as good as the words to compare with. The
//! words themselves are there for the instructions that the runtime may have to do, or tell of, by hand, but not those of loads and stores:
//! nearly all are such, few of them ever fault, and then the word is [read again](is_read_again) from the guest's memory.
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use unit::{Reloc, Stub, Unit, locate};

use crate::PAGE;
use crate::reader::{Reader, Short, number, varint};
use crate::sha256::Hash;

/// How many words there are and in how many ranges. The start and end of each range, in 2 bytes each. Then all words, if
/// they are not more than `FEW`. Otherwise their digest, how many are kept, and if any, for each word a bit, set if it is
/// kept, and those that are.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    count: u32,
    ranges: &'a [[u8; 4]],
    /// `None`: `kept` has them all.
    digest: Option<&'a [u8; DIGEST]>,
    bits: &'a [u8],
    kept: &'a [[u8; 4]],
}

const DIGEST: usize = 32;

/// So many words take no more than their digest. Half of all units have no more.
const FEW: usize = DIGEST / 4;

/// Some words of a page.
#[derive(Clone)]
pub struct Words(Vec<u64>);

impl Words {
    /// None of a page's.
    pub fn of_page() -> Words {
        Words(vec![0; PAGE as usize / 4 / 64])
    }

    /// Nothing, if the pages have no such word.
    pub fn add(&mut self, word: u32) {
        if let Some(bits) = self.0.get_mut(word as usize / 64) {
            *bits |= 1 << (word % 64);
        }
    }

    pub fn has(&self, word: u32) -> bool {
        let bits = self.0.get(word as usize / 64);
        bits.is_some_and(|bits| bits >> (word % 64) & 1 != 0)
    }

    fn is_empty(&self) -> bool {
        self.0.iter().fold(0, |all, bits| all | bits) == 0
    }

    /// As few ranges as have them all.
    pub fn ranges(&self) -> Vec<Range<u32>> {
        let mut ranges: Vec<Range<u32>> = Vec::new();
        for (first, &bits) in (0..).step_by(64).zip(&self.0) {
            let mut left = bits;
            while left != 0 {
                let start = left.trailing_zeros();
                let len = (left >> start).trailing_ones();
                match ranges.last_mut() {
                    Some(range) if range.end == first + start => range.end += len,
                    _ => ranges.push(first + start..first + start + len),
                }
                left &= u64::MAX.checked_shl(start + len).unwrap_or(0);
            }
        }
        ranges
    }
}

/// Which words of a unit are kept.
pub fn kept_of(unit: &Unit, words: &[u32]) -> Words {
    let stubs = || {
        let stubs = unit.relocs.iter().filter_map(|reloc| match *reloc {
            Reloc::Stub {
                id: Stub::Lookup | Stub::Link | Stub::Site,
                ..
            } => None,
            Reloc::Stub { at, .. } => locate(&unit.side, at),
            _ => None,
        });
        stubs.map(|row| row.word)
    };
    let its = |range: &Range<u32>| &words[range.start as usize..range.end as usize];
    let any = |its: &[u32]| {
        its.iter()
            .fold(false, |any, &word| any | may_be_asked_for(word))
    };
    // Most units have none at all.
    if !unit
        .used
        .iter()
        .fold(false, |all, range| all | any(its(range)))
        && stubs().next().is_none()
    {
        return Words(Vec::new());
    }
    let mut kept = Words::of_page();
    for row in &unit.side {
        // Whether one is kept is as good as random, so this is no branch.
        let word = words.get(row.word as usize).copied().unwrap_or_default();
        if let Some(bits) = kept.0.get_mut(row.word as usize / 64) {
            *bits |= u64::from(may_be_asked_for(word)) << (row.word % 64);
        }
    }
    stubs().for_each(|word| kept.add(word));
    kept
}

/// Adds the source of a unit to `bytes`, that is made from these ranges of `words`, its pages'.
pub fn pack(bytes: &mut Vec<u8>, used: &[Range<u32>], kept: &Words, words: &[u32]) {
    let its = used
        .iter()
        .map(|range| &words[range.start as usize..range.end as usize]);
    let count: usize = its.clone().map(<[u32]>::len).sum();
    varint(bytes, count as u32);
    varint(bytes, used.len() as u32);
    for range in used {
        bytes.extend((range.end << 16 | range.start).to_le_bytes());
    }
    if count <= FEW {
        for word in its.flatten() {
            bytes.extend(word.to_le_bytes());
        }
        return;
    }
    bytes.extend(digest(its));
    // As most units.
    if kept.is_empty() {
        varint(bytes, 0);
        return;
    }
    let mut bits = vec![0; count.div_ceil(8)];
    let (mut n, mut there) = (0, 0);
    // One more than there can be, as each goes to the next place and stays there if it is kept.
    let mut its = vec![0; 4 * (count + 1)];
    for range in used {
        for at in range.clone() {
            let is_kept = kept.has(at);
            bits[n / 8] |= u8::from(is_kept) << (n % 8);
            n += 1;
            its[4 * there..][..4].copy_from_slice(&words[at as usize].to_le_bytes());
            there += usize::from(is_kept);
        }
    }
    varint(bytes, there as u32);
    if there > 0 {
        bytes.extend(bits);
        bytes.extend(&its[..4 * there]);
    }
}

impl<'a> Source<'a> {
    pub fn read(read: &mut Reader<'a>) -> Result<Source<'a>, Short> {
        let count = read.varint()?;
        let ranges = read.varint()?;
        let ranges = read.items(ranges)?;
        if count as usize <= FEW {
            return Ok(Source {
                count,
                ranges,
                digest: None,
                bits: &[],
                kept: read.items(count)?,
            });
        }
        let digest = read.bytes(DIGEST)?.as_array().ok_or(Short)?;
        let kept = read.varint()?;
        let bits = if kept > 0 { count.div_ceil(8) } else { 0 };
        let bits = read.bytes(bits as usize)?;
        Ok(Source {
            count,
            ranges,
            digest: Some(digest),
            bits,
            kept: read.items(kept)?,
        })
    }

    /// Whether the ranges are sorted, end at `most` or before it, and have as many words as they should.
    pub fn is_sound(&self, most: u32) -> bool {
        let mut before = 0;
        let mut count = 0;
        for (start, end) in self.ranges() {
            if start < before || end <= start || end > most {
                return false;
            }
            (before, count) = (end, count + end - start);
        }
        count > 0 && self.count == count
    }

    /// The bytes of its digest, of the words themselves, and of what says which words they are.
    pub fn parts(&self) -> [usize; 3] {
        let digest = if self.digest.is_some() { DIGEST } else { 0 };
        let which = size_of_val(self.ranges) + self.bits.len();
        [digest, size_of_val(self.kept), which]
    }

    /// The start and end of each range of words.
    pub fn ranges(&self) -> impl Iterator<Item = (u32, u32)> + use<'a> {
        let ranges = self.ranges.iter();
        ranges.map(|range| (number(range, 0) & 0xffff, number(range, 0) >> 16))
    }

    /// Whether the unit was made from `word`.
    pub fn uses(&self, word: u32) -> bool {
        place(self.ranges(), word).is_some()
    }

    /// Whether `page` has the same words where these are from.
    pub fn is_of(&self, page: &[u32]) -> bool {
        let its = |(start, end)| page.get(start as usize..end as usize);
        if !self.ranges().all(|range| its(range).is_some()) {
            return false;
        }
        self.is_all(self.ranges().filter_map(its))
    }

    /// Whether the same words are there now. `read` copies those from one of the page on, or says that it can't, and `room` is for them.
    pub fn is_still(
        &self,
        room: &mut Vec<u32>,
        mut read: impl FnMut(u32, &mut [u32]) -> bool,
    ) -> bool {
        room.clear();
        for (start, end) in self.ranges() {
            let before = room.len();
            room.resize(before + (end - start) as usize, 0);
            if !read(start, &mut room[before..]) {
                return false;
            }
        }
        self.is_all([&room[..]].into_iter())
    }

    /// Whether these are its words, one range behind the other.
    fn is_all<'b>(&self, its: impl Iterator<Item = &'b [u32]>) -> bool {
        match self.digest {
            Some(all) => digest(its) == *all,
            None => its
                .flatten()
                .map(|word| word.to_le_bytes())
                .eq(self.kept.iter().copied()),
        }
    }

    /// A number for the words and where they are from. Others have another, nearly always.
    pub fn number(&self) -> u32 {
        let first = self.digest.map_or(0, |digest| number(digest, 0));
        let few = self.kept.iter().filter(|_| self.digest.is_none());
        self.ranges.iter().chain(few).fold(first, |sum, item| {
            (sum ^ number(item, 0)).wrapping_mul(0x0100_0193)
        })
    }

    /// A word, if it is of an instruction that a row begins with and that somebody may ask for. Of a few words, any.
    pub fn word(&self, word: u32) -> Option<u32> {
        let n = place(self.ranges(), word)?;
        let index = if self.digest.is_some() {
            let (before, last) = (self.bits.get(..n / 8)?, *self.bits.get(n / 8)?);
            if last >> (n % 8) & 1 == 0 {
                return None;
            }
            let below = last & ((1 << (n % 8)) - 1);
            let (eights, rest) = before.as_chunks();
            let ones = eights
                .iter()
                .map(|bits| u64::from_le_bytes(*bits).count_ones());
            let rest = rest.iter().map(|bits| bits.count_ones());
            (ones.sum::<u32>() + rest.sum::<u32>() + below.count_ones()) as usize
        } else {
            n
        };
        self.kept.get(index).map(|word| u32::from_le_bytes(*word))
    }

    /// The words that [`Source::word`] has. Those that it has only as they are few, and that are [read again](is_read_again) otherwise, are not
    /// among them.
    pub fn kept(&self) -> impl Iterator<Item = u32> + use<'a> {
        let (few, bits, kept) = (self.digest.is_none(), self.bits, self.kept);
        let words = self.ranges().flat_map(|(start, end)| start..end);
        let is_kept = move |n: usize| {
            if few {
                kept.get(n)
                    .is_some_and(|word| !is_read_again(u32::from_le_bytes(*word)))
            } else {
                bits.get(n / 8).is_some_and(|b| b >> (n % 8) & 1 != 0)
            }
        };
        words
            .enumerate()
            .filter_map(move |(n, word)| is_kept(n).then_some(word))
    }
}

fn digest<'a>(words: impl Iterator<Item = &'a [u32]>) -> [u8; DIGEST] {
    let mut hash = Hash::new();
    words.for_each(|words| hash.add(words));
    let mut bytes = [0; DIGEST];
    for (to, word) in bytes.as_chunks_mut().0.iter_mut().zip(hash.end()) {
        *to = u32::to_le_bytes(word);
    }
    bytes
}

/// Which one of all words in the ranges a word is.
fn place(ranges: impl Iterator<Item = (u32, u32)>, word: u32) -> Option<usize> {
    let mut before = 0;
    for (start, end) in ranges {
        if (start..end).contains(&word) {
            return Some((before + word - start) as usize);
        }
        before += end - start;
    }
    None
}

/// Whether it is a load or a store of any kind, whose word no unit keeps but one of a few words: whoever needs it reads it where the
/// unit is from, and sees to it that it is still the one.
#[must_use]
pub const fn is_read_again(word: u32) -> bool {
    word >> 27 & 1 == 1 && word >> 25 & 1 == 0
}

/// Whether the CPU may leave the code of an instruction where it stands, for a fault or a trap, and its word is kept for that: not that of
/// integer arithmetic, nor of a branch. Where the translator had such a one done by hand, there is a stub.
fn may_be_asked_for(word: u32) -> bool {
    /// By the highest 8 bits, which also say whether it is [read again](is_read_again).
    static MAY: [bool; 256] = {
        /// Data processing with an immediate, and with registers.
        const IMMEDIATE: u8 = 0b100;
        const REGISTERS: u8 = 0b101;
        let mut may = [true; 256];
        let mut high = 0;
        while high < 256 {
            let byte = high as u8;
            let is_branch = byte >> 2 & 0x1f == 0b00101 // B, BL
                || matches!(byte & 0x7e, 0b011_0100 | 0b011_0110) // CBZ, TBZ and their opposites
                || byte == 0b0101_0100; // B.cond
            may[high] = !(is_branch
                || byte >> 2 & 7 == IMMEDIATE
                || byte >> 1 & 7 == REGISTERS
                || is_read_again((high as u32) << 24));
            high += 1;
        }
        may
    };
    MAY[(word >> 24) as usize]
}

#[cfg(test)]
mod tests {
    use unit::{FlagsAt, MapId, Row};

    use super::*;

    const ADD: u32 = 0x8b02_0020;
    const MOV: u32 = 0xd280_0000;
    const B: u32 = 0x1400_0001;
    const CBZ: u32 = 0xb400_0040;
    const TBNZ: u32 = 0x3700_0040;
    const B_EQ: u32 = 0x5400_0040;
    const LDR: u32 = 0xf940_0020;
    const STP: u32 = 0xa900_0440;
    const LDR_V: u32 = 0x3dc0_0020;
    const FADD: u32 = 0x1e62_2820;
    const MSR: u32 = 0xd518_1000;
    const SVC: u32 = 0xd400_0001;
    const ERET: u32 = 0xd69f_03e0;
    const UDF: u32 = 0;

    /// A page, and a unit of two ranges of it with a row of 4 bytes for each instruction but the last of the first
    /// range.
    fn page() -> (Vec<u32>, Unit) {
        let mut words = vec![ADD; 4096];
        words[3..11].copy_from_slice(&[MOV, B, LDR, CBZ, STP, TBNZ, FADD, LDR]);
        words[90..98].copy_from_slice(&[MSR, B_EQ, SVC, LDR_V, ERET, ADD, UDF, ADD]);
        let used = vec![3..11, 60..98];
        let row = |(n, word)| Row {
            host: n as u32 * 4,
            word,
            len: 1,
            flags: FlagsAt::Saved,
            map: MapId::PLAN,
            commit: 0,
            enter: false,
        };
        let rows = (3..10).chain(60..98);
        let relocs = [(Stub::Lookup, 5), (Stub::Op(3), 44)];
        let unit = Unit {
            side: rows.enumerate().map(row).collect(),
            used,
            relocs: relocs
                .map(|(id, row)| Reloc::Stub {
                    at: row * 4 + 1,
                    id,
                })
                .into(),
            ..Unit::default()
        };
        (words, unit)
    }

    #[test]
    fn a_word_is_there_if_the_cpu_or_a_stub_may_ask_for_it() {
        let (words, unit) = page();
        let mut bytes = Vec::new();
        pack(&mut bytes, &unit.used, &kept_of(&unit, &words), &words);
        let source = Source::read(&mut Reader(&bytes)).unwrap();
        assert!(source.is_sound(98) && !source.is_sound(97));
        let there: Vec<u32> = (0..4096).filter(|&n| source.word(n).is_some()).collect();
        // The last one is arithmetic with a stub. The loads and the store are read again.
        assert_eq!(there, [9, 90, 92, 94, 96, 97]);
        for word in [LDR, STP, LDR_V] {
            assert!(is_read_again(word));
        }
        for word in [ADD, MOV, B, CBZ, FADD, MSR, SVC, UDF] {
            assert!(!is_read_again(word));
        }
    }

    #[test]
    fn a_page_is_the_same_if_every_word_used_is() {
        let (mut words, unit) = page();
        let mut bytes = Vec::new();
        pack(&mut bytes, &unit.used, &kept_of(&unit, &words), &words);
        let source = Source::read(&mut Reader(&bytes)).unwrap();
        assert!(source.is_sound(98) && !source.is_sound(97));
        for n in 0..100 {
            let used = unit.used.iter().any(|range| range.contains(&(n as u32)));
            words[n] ^= 1 << (n % 32);
            assert_eq!(source.is_of(&words), !used, "{n}");
            words[n] ^= 1 << (n % 32);
        }
        assert!(source.is_of(&words[..98]) && !source.is_of(&words[..97]));
    }
}
