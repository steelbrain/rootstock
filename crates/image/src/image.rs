//! Units as the cache keeps them and as the translation file has them: one run of bytes each.
//!
//! | Part | Contents |
//! |---|---|
//! | Length | of all that follows, 4 bytes |
//! | Notes | their length and then what is kept beside the code: [`Notes`] |
//! | Ways out | where the branch is in the code, and the ARM word it goes to, counted from the page's first |
//! | Relocations | the places that depend on where the code lies, or on its page's address |
//! | Words | those it was made from, unless they are left out: the digest in the notes does as well to compare |
//! | Code | the rest |
//!
//! So a unit of the file gets into the cache by copying its code and its notes, and by one pass over the ways out and
//! the relocations. Nothing in it depends on a space or on where the page is. What one run made of a page is one unit in
//! the file, with all the entries, and with branches between them that go straight there.
//!
//! Numbers are little-endian, and lists have their length in front.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Range;
#[cfg(debug_assertions)]
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use unit::{
    CALL, EntryPoint, Exit, JCC, JMP, Low, Made, Malformed, MapId, RegisterMap, Reloc, Row, Stub,
    Unit,
};

use crate::entered::{self, Entered};
use crate::lows::{self, Lows};
use crate::maps::{Homes, Maps};
use crate::reader::{Reader, Short, list, number, pair, varint};
use crate::side::Side;
use crate::source::{Source, Words};
use crate::trail::{self, Trail};
use crate::{PAGE, REGION_PAGES, maps, side, source};

/// A row and where the registers are there.
pub struct Named {
    pub row: Row,
    /// The unit's own map, if the row names one.
    pub map: Option<Homes>,
    /// [`RegisterMap::made`], if it is a region.
    pub made: Option<Vec<(u8, Made)>>,
}

impl Named {
    fn in_region((row, map): (Row, RegisterMap)) -> Named {
        Named {
            row,
            map: Some(Homes::of(&map)),
            made: Some(map.made),
        }
    }
}

/// A unit as bytes, checked. Copies share them, and so do the units of one record of the file.
#[derive(Clone, Debug)]
pub struct Image {
    bytes: Arc<Vec<u8>>,
    at: u32,
    /// It has been in the translation file, so this start may not have made it.
    #[cfg(feature = "checks")]
    is_read: bool,
}

/// The parts of an [`Image`].
#[derive(Clone, Copy)]
pub struct View<'a> {
    pub notes: &'a [u8],
    exits: &'a [[u8; 8]],
    relocs: &'a [[u8; RELOC]],
    words: &'a [[u8; 4]],
    pub code: &'a [u8],
}

/// A branch of a unit to a word of its page, or of another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Way {
    /// The last byte of its opcode. The displacement is behind it.
    pub host: u32,
    /// Counted from the page's first word.
    pub word: i32,
    /// See [`Exit::stays`].
    pub stays: bool,
}

impl Image {
    /// Packs a unit. `words` are its page's, and stay with it. Those of a region's pages follow one another.
    ///
    /// # Errors
    ///
    /// The unit is none that can be placed.
    pub fn new(unit: &Unit, words: &[u32]) -> Result<Image, Malformed> {
        let mut bytes = Vec::new();
        write(&mut bytes, unit, words)?;
        // What it had to spare would stay.
        bytes.shrink_to_fit();
        Ok(Image {
            bytes: Arc::new(bytes),
            at: 0,
            #[cfg(feature = "checks")]
            is_read: false,
        })
    }

    /// The units of a record from this byte on. It ends at what is none, and one that can't be placed is left out.
    pub fn all_of(record: &Arc<Vec<u8>>, from: usize) -> impl Iterator<Item = Image> {
        let mut rest = Reader(record.get(from..).unwrap_or_default());
        core::iter::from_fn(move || {
            let at = u32::try_from(record.len() - rest.0.len()).ok()?;
            let len = rest.u32().ok()? as usize;
            let view = View::read(rest.bytes(len).ok()?).ok()?;
            Some(view.check().is_ok().then(|| Image {
                bytes: record.clone(),
                at,
                #[cfg(feature = "checks")]
                is_read: true,
            }))
        })
        .flatten()
    }

    /// How many pages it has words of. One that has any of others than its own is a region, for `cache::Cache::place_region`.
    #[must_use]
    pub fn pages(&self) -> usize {
        let last = Notes::of(self.view().notes).source.ranges().last();
        last.map_or(0, |(_, end)| (end as usize).div_ceil(PAGE as usize / 4))
    }

    /// Whether it came from the translation file. This start may have written it there all the same.
    #[cfg(feature = "checks")]
    #[must_use]
    pub fn is_read(&self) -> bool {
        self.is_read
    }

    pub fn view(&self) -> View<'_> {
        let mut read = Reader(&self.bytes[self.at as usize..]);
        let view = read
            .u32()
            .and_then(|len| read.bytes(len as usize))
            .and_then(View::read);
        match view {
            Ok(view) => view,
            Err(Short) => unreachable!("a unit that was checked can't be read"),
        }
    }

    /// Where the code of a word begins, if the unit can be entered there.
    #[must_use]
    pub fn entry(&self, word: u32) -> Option<u32> {
        self.view().entered().of(word)
    }

    /// The words that it can be entered at.
    pub fn entries(&self) -> impl Iterator<Item = u32> {
        self.view().entries().map(|entry| entry.word)
    }

    /// Whether `words`, a page's, are at their places what it was made from.
    #[must_use]
    pub fn is_of(&self, words: &[u32]) -> bool {
        self.view().notes().source.is_of(words)
    }

    /// The unit again. `None`: there is no memory for it.
    #[must_use]
    pub fn unit(&self) -> Option<Unit> {
        unpack(&self.view())
    }

    /// Whether it was made of [several pages](Unit::is_region).
    #[must_use]
    pub fn is_region(&self) -> bool {
        self.view().notes().trail.is_region()
    }

    /// Whether it was made from this word of its page, among others.
    pub fn uses(&self, word: u32) -> bool {
        self.view().notes().source.uses(word)
    }

    /// Whether it is this very one.
    pub fn is(&self, other: &Image) -> bool {
        self.at == other.at && Arc::ptr_eq(&self.bytes, &other.bytes)
    }

    /// All that it shares with others.
    pub fn record(&self) -> &Arc<Vec<u8>> {
        &self.bytes
    }

    /// The bytes that a placed unit takes for it, where it is kept to compare with.
    pub fn kept_to_compare(&self) -> usize {
        if cfg!(feature = "checks") {
            // And the counts and the vector.
            block(self.bytes()) + 48
        } else {
            0
        }
    }

    pub fn bytes(&self) -> &[u8] {
        let bytes = &self.bytes[self.at as usize..];
        &bytes[..4 + number(bytes, 0) as usize]
    }
}

/// Adds a unit to `bytes`. `words` are its page's, or one after the other those of all the pages of a region, and those that it is made
/// from stay with it.
fn write(bytes: &mut Vec<u8>, unit: &Unit, words: &[u32]) -> Result<(), Malformed> {
    unit.check()?;
    let most = words.len().min(REGION_PAGES * PAGE as usize / 4);
    let ends = |range: &Range<u32>| range.end as usize <= most;
    if !unit.used.iter().all(ends) {
        return Err(Malformed::Used);
    }
    let exits = unit.exits.iter().map(|exit| {
        let word = (exit.target % 4 == 0).then_some(exit.target / 4);
        let word = word.and_then(|word| i32::try_from(word).ok());
        let word = word.ok_or(Malformed::Exits)?;
        Ok(way(Way {
            host: exit.host,
            word,
            stays: exit.stays,
        }))
    });
    let exits = exits.collect::<Result<Vec<_>, _>>()?;

    let mut trail = Vec::new();
    let (mut side, mut maps) = (&unit.side[..], &unit.maps[..]);
    if unit.is_region {
        // The runtime would take the registers and go on in it, where their places have something else.
        let returns =
            |reloc: &Reloc| matches!(reloc, Reloc::Stub { id, .. } if id.behind().is_some());
        if unit.relocs.iter().any(returns) {
            return Err(Malformed::Relocs);
        }
        trail::pack(&mut trail, side, maps)?;
        (side, maps) = (&[], &[]);
    }
    let mut rows = side::Packer::new(side.len());
    rows.add_all(side);
    let maps: Vec<Homes> = maps.iter().map(Homes::of).collect();
    let relocs: Vec<_> = unit.relocs.iter().copied().map(reloc_code).collect();
    let entries = unit.entries.iter();
    let entries: Vec<_> = entries.map(|entry| pair(entry.word, entry.host)).collect();
    let start = bytes.len();
    let parts = Parts {
        used: &unit.used,
        kept: &source::kept_of(unit, words),
        words,
        rows,
        maps: &maps,
        trail: &trail,
        low: &unit.low,
        entries: &entries,
        exits: &exits,
        relocs: &relocs,
        code: &unit.code,
    };
    parts.write(bytes, true);
    let compares = cfg!(any(debug_assertions, feature = "checks"));
    assert!(
        !compares || is_exact(unit, words, &bytes[start + 4..]),
        "a unit's bytes say something else"
    );
    Ok(())
}

/// What a unit's bytes are made of.
pub struct Parts<'a> {
    /// The words that it was made from, and which of them are kept. `words` has all of its page's.
    pub used: &'a [Range<u32>],
    pub kept: &'a Words,
    pub words: &'a [u32],
    pub rows: side::Packer,
    pub maps: &'a [Homes],
    /// The rows and maps of a region, which has none of the others.
    pub trail: &'a [u8],
    /// [`Unit::low`].
    pub low: &'a [Low],
    pub entries: &'a [[u8; 8]],
    pub exits: &'a [[u8; 8]],
    pub relocs: &'a [[u8; RELOC]],
    pub code: &'a [u8],
}

impl Parts<'_> {
    /// Adds the unit to `bytes`, with the words it was made from if `whole`.
    pub fn write(self, bytes: &mut Vec<u8>, whole: bool) {
        let start = bytes.len();
        // Of most units, for all that isn't in lists.
        bytes.reserve(256 + self.rows.bytes() + 16 * self.maps.len() + self.trail.len());
        bytes.extend([0; 8]);
        let entries = self.entries.iter().map(|entry| EntryPoint {
            word: number(entry, 0),
            host: number(entry, 4),
        });
        entered::pack(bytes, entries);
        source::pack(bytes, self.used, self.kept, self.words);
        self.rows.finish(bytes);
        maps::pack(bytes, self.maps.iter().copied());
        // Few units have any, so for the others that takes no byte.
        let has_low = !self.low.is_empty();
        varint(bytes, (self.trail.len() as u32) << 1 | u32::from(has_low));
        if has_low {
            lows::pack(bytes, self.low);
        }
        bytes.extend(self.trail);
        let mut last = 0;
        for reloc in self.relocs.iter().filter(|reloc| reloc[0] == GUEST_PC) {
            let at = number(reloc, 1);
            // They are in the order of the code. If one were not, the sum would come round to it.
            varint(bytes, at.wrapping_sub(last));
            last = at;
        }
        fill(bytes, start + 4);

        let its = |range: &Range<u32>| &self.words[range.start as usize..range.end as usize];
        let count: usize = self
            .used
            .iter()
            .filter(|_| whole)
            .map(ExactSizeIterator::len)
            .sum();
        let lists = size_of_val(self.exits) + size_of_val(self.relocs) + 4 * count;
        let rest = 3 * 4 + lists + self.code.len();
        // One alone is to have no byte more, and one of many has others behind it.
        if start == 0 {
            bytes.reserve_exact(rest);
        } else {
            bytes.reserve(rest);
        }
        list(bytes, self.exits.iter().copied());
        list(bytes, self.relocs.iter().copied());
        bytes.extend((count as u32).to_le_bytes());
        for word in self.used.iter().filter(|_| whole).flat_map(its) {
            bytes.extend(word.to_le_bytes());
        }
        bytes.extend(self.code);
        fill(bytes, start);
    }
}

/// Writes at `at` how many bytes there are behind these 4.
fn fill(bytes: &mut [u8], at: usize) {
    let len = (bytes.len() - at - 4) as u32;
    bytes[at..at + 4].copy_from_slice(&len.to_le_bytes());
}

/// Of the place in the code, which has less than 2 GiB: the branch stays an exit.
const STAYS: u32 = 1 << 31;

pub fn way(way: Way) -> [u8; 8] {
    let stays = if way.stays { STAYS } else { 0 };
    pair(way.host | stays, way.word.cast_unsigned())
}

fn way_of(bytes: [u8; 8]) -> Way {
    let host = number(&bytes, 0);
    Way {
        host: host & !STAYS,
        word: number(&bytes, 4).cast_signed(),
        stays: host & STAYS != 0,
    }
}

impl<'a> View<'a> {
    fn read(bytes: &'a [u8]) -> Result<View<'a>, Short> {
        let mut read = Reader(bytes);
        let len = read.u32()? as usize;
        Ok(View {
            notes: read.bytes(len)?,
            exits: read.list()?,
            relocs: read.list()?,
            words: read.list()?,
            code: read.0,
        })
    }

    /// Checks all that placing the unit relies on. Its rows are read only where a vCPU leaves it, each within the bytes.
    fn check(&self) -> Result<(), Malformed> {
        let len = u32::try_from(self.code.len()).unwrap_or(u32::MAX);
        if len == 0 || len > i32::MAX as u32 {
            return Err(Malformed::Code);
        }
        let inside = |at: u32, size: u32| at.checked_add(size).is_some_and(|end| end <= len);
        let notes = Notes::read(self.notes).map_err(|Short| Malformed::Side)?;
        let need = |holds: bool, or: Malformed| if holds { Ok(()) } else { Err(or) };
        need(
            notes
                .source
                .is_sound((REGION_PAGES as u64 * PAGE / 4) as u32),
            Malformed::Used,
        )?;

        let mut relocs = self.relocs();
        let own = relocs.clone().flatten().filter_map(|reloc| match reloc {
            Reloc::GuestPc { at, .. } => Some(at),
            _ => None,
        });
        need(notes.pcs().eq(own), Malformed::Relocs)?;
        let sized = |reloc: Option<Reloc>| match reloc {
            Some(Reloc::GuestPc { at, .. }) => inside(at, 8),
            Some(Reloc::Stub { at, .. } | Reloc::Known { at, .. }) => inside(at, 4),
            // Where it leads in the unit is read from the code as it was made.
            Some(Reloc::Site { at }) => at % 4 == 0 && inside(at, 4) && inside(self.leads(at), 1),
            None => false,
        };
        need(relocs.all(sized), Malformed::Relocs)?;

        let good = |entry: EntryPoint| inside(entry.host, 1) && notes.source.uses(entry.word);
        need(notes.entered.is_sound(good), Malformed::Entries)?;

        let is_branch = |at: u32| match self.code[at as usize] {
            JMP | CALL => true,
            0x80..=0x8f => at > 0 && self.code[at as usize - 1] == JCC,
            _ => false,
        };
        let good = |way: Way| inside(way.host, 5) && way.host % 4 == 3 && is_branch(way.host);
        need(self.exits().all(good), Malformed::Exits)?;
        let count = notes.source.ranges().map(|(start, end)| end - start);
        need(
            self.words.is_empty() || self.words.len() == count.sum::<u32>() as usize,
            Malformed::Used,
        )
    }

    pub fn entries(&self) -> impl ExactSizeIterator<Item = EntryPoint> + Clone + use<'a> {
        self.entered().all()
    }

    fn entered(&self) -> Entered<'a> {
        Notes::entered(self.notes)
    }

    pub fn exits(&self) -> impl ExactSizeIterator<Item = Way> + Clone + use<'a> {
        self.exits.iter().map(|&way| way_of(way))
    }

    /// As their bytes, with the code `further` behind.
    pub fn relocs_moved(&self, further: u32) -> impl Iterator<Item = [u8; RELOC]> + use<'a> {
        self.relocs.iter().map(move |reloc| {
            let mut moved = *reloc;
            moved[1..5].copy_from_slice(&(number(reloc, 1) + further).to_le_bytes());
            moved
        })
    }

    /// Where the displacement at `at` leads.
    fn leads(&self, at: u32) -> u32 {
        (at + 4).wrapping_add(number(&self.code[at as usize..], 0))
    }

    /// The places of [`Reloc::Site`], each with where it leads in the unit.
    pub fn sites(&self) -> impl Iterator<Item = (u32, u32)> + Clone + use<'a> {
        let view = *self;
        view.relocs()
            .flatten()
            .filter_map(move |reloc| match reloc {
                Reloc::Site { at } => Some((at, view.leads(at))),
                _ => None,
            })
    }

    /// `None` for one that means nothing.
    pub fn relocs(&self) -> impl Iterator<Item = Option<Reloc>> + Clone + use<'a> {
        self.relocs.iter().map(|&reloc| reloc_of(reloc))
    }

    pub fn notes(&self) -> Notes<'a> {
        Notes::of(self.notes)
    }

    /// The words it was made from and their places in the page, if it has them.
    pub fn words(&self) -> impl Iterator<Item = (u32, u32)> + use<'a> {
        let ranges = self.notes().source.ranges();
        let places = ranges.flat_map(|(start, end)| start..end);
        places.zip(self.words.iter().map(|word| u32::from_le_bytes(*word)))
    }

    /// Whether it has its words.
    pub fn has_words(&self) -> bool {
        !self.words.is_empty()
    }
}

/// What is kept about a unit beside its code: the words it was made from, its rows, their register maps, and where the
/// code has an ARM address, in 8 bytes that go with its page's.
#[derive(Clone, Copy)]
pub struct Notes<'a> {
    /// The words that it is entered at.
    pub entered: Entered<'a>,
    pub source: Source<'a>,
    pub side: Side<'a>,
    pub maps: Maps<'a>,
    /// The rows if it is a region: it has none in `side`.
    pub trail: Trail<'a>,
    /// [`Unit::low`].
    pub low: Lows<'a>,
    /// How far each is behind the one before: [`varint`].
    pcs: &'a [u8],
}

/// How often notes were unpacked. To ask a unit for each word of a page took ten times as long as to translate it, and nobody saw it, so
/// a test holds how often that may be.
#[cfg(debug_assertions)]
pub static UNPACKED: AtomicU64 = AtomicU64::new(0);

/// What a unit's notes are made of.
pub const PARTS: [&str; 10] = [
    "entries",
    "digests",
    "words",
    "which words",
    "rows",
    "starts of rows",
    "maps",
    "ARM addresses",
    "lengths",
    "rounding",
];

impl<'a> Notes<'a> {
    fn read(bytes: &'a [u8]) -> Result<Notes<'a>, Short> {
        #[cfg(debug_assertions)]
        UNPACKED.fetch_add(1, Relaxed);
        let mut read = Reader(bytes);
        let entered = Entered::read(&mut read)?;
        let source = Source::read(&mut read)?;
        let side = Side::read(&mut read)?;
        let maps = Maps::read(&mut read)?;
        let len = read.varint()?;
        let low = if len & 1 != 0 {
            Lows::read(&mut read)?
        } else {
            Lows::default()
        };
        Ok(Notes {
            entered,
            source,
            side,
            maps,
            trail: Trail(read.bytes(len as usize >> 1)?),
            low,
            pcs: read.0,
        })
    }

    /// How many bytes each part takes, by [`PARTS`]: the last is what the allocator adds.
    pub fn parts(bytes: &[u8]) -> [usize; PARTS.len()] {
        let notes = Notes::of(bytes);
        let [digest, words, bits] = notes.source.parts();
        let [rows, index] = notes.side.parts();
        let (maps, pcs) = (notes.maps.bytes(), notes.pcs.len());
        let entries = notes.entered.bytes();
        let known = entries + digest + words + bits + rows + index + maps + pcs;
        let lengths = bytes.len() - known;
        let added = block(bytes) - bytes.len();
        [
            entries, digest, words, bits, rows, index, maps, pcs, lengths, added,
        ]
    }

    /// The row that holds a host offset.
    pub fn row(&self, host: u32) -> Option<Named> {
        if self.trail.is_region() {
            return self.trail.locate(host).map(Named::in_region);
        }
        self.mapped(self.side.locate(host)?)
    }

    /// The first row that starts behind it.
    pub fn row_behind(&self, host: u32) -> Option<Named> {
        if self.trail.is_region() {
            return self.trail.behind(host).map(Named::in_region);
        }
        self.mapped(self.side.behind(host)?)
    }

    pub fn mapped(&self, row: Row) -> Option<Named> {
        let map = match row.map.index() {
            Some(index) => Some(self.maps.get(index)?),
            None => None,
        };
        Some(Named {
            row,
            map,
            made: None,
        })
    }

    /// Where the code has an ARM address.
    pub fn pcs(&self) -> impl Iterator<Item = u32> + use<'a> {
        Notes::pcs_in(self.pcs)
    }

    /// The bytes that say so, which are the last of the notes.
    pub fn pcs_bytes(&self) -> &'a [u8] {
        self.pcs
    }

    /// What they say.
    pub fn pcs_in(bytes: &'a [u8]) -> impl Iterator<Item = u32> + use<'a> {
        let mut read = Reader(bytes);
        let mut at = 0_u32;
        core::iter::from_fn(move || {
            at = at.wrapping_add(read.varint().ok()?);
            Some(at)
        })
    }

    /// [`Notes::entered`] of a unit that was checked, without a look at the rest.
    pub fn entered(bytes: &'a [u8]) -> Entered<'a> {
        Entered::read(&mut Reader(bytes)).unwrap_or_default()
    }

    /// The notes of a unit that was checked.
    pub fn of(bytes: &'a [u8]) -> Notes<'a> {
        match Notes::read(bytes) {
            Ok(notes) => notes,
            Err(Short) => unreachable!("a unit that was checked has no notes"),
        }
    }
}

/// What an allocation takes by the monitor's allocator: up to 32 KiB it has eight sizes between one power of two and the
/// next, and above that powers of two.
pub fn block<T: ?Sized>(of: &T) -> usize {
    rounded(size_of_val(of))
}

/// The same by its size.
pub const fn rounded(bytes: usize) -> usize {
    match bytes {
        0 => 0,
        bytes @ 1..=128 => bytes.next_multiple_of(16),
        bytes @ ..=0x8000 => bytes.next_multiple_of(1 << ((bytes - 1).ilog2() - 3)),
        bytes => bytes.next_power_of_two(),
    }
}

/// Whether what is kept about a unit's rows says what the translator did: a wrong answer would only show as
/// wrong registers after a rare fault.
fn is_exact(unit: &Unit, words: &[u32], bytes: &[u8]) -> bool {
    let Ok(view) = View::read(bytes) else {
        return false;
    };
    let Notes {
        source,
        side,
        maps,
        trail,
        low,
        ..
    } = view.notes();
    if !low.all().eq(unit.low.iter().copied()) {
        return false;
    }
    if unit.is_region {
        // The same map may have several numbers, and is given one.
        fn of<'a>(maps: &'a [RegisterMap]) -> impl Fn(&Row) -> (Row, Option<&'a RegisterMap>) {
            let map = |row: &Row| row.map.index().and_then(|index| maps.get(index));
            move |row| {
                let named = Row {
                    map: MapId::PLAN,
                    ..*row
                };
                (named, map(row))
            }
        }
        let (rows, maps) = trail.all();
        return view.check().is_ok()
            && (rows.iter().map(of(&maps))).eq(unit.side.iter().map(of(&unit.maps)));
    }
    let rows = &unit.side;
    let word = |row: &Row| {
        let kept = source.word(row.word);
        kept.is_none_or(|kept| words.get(row.word as usize) == Some(&kept))
    };
    let ends = rows.iter().skip(1).map(|row| row.host - 1);
    view.check().is_ok()
        && side.rows().eq(rows.iter().copied())
        && rows.iter().zip(rows.iter().skip(1)).all(|(row, next)| {
            side.behind(row.host) == Some(*next) && side.locate(row.host) == Some(*row)
        })
        && ends
            .zip(rows)
            .all(|(end, row)| side.locate(end) == Some(*row))
        && maps.all().eq(unit.maps.iter().map(Homes::of))
        && rows.iter().all(word)
}

/// The unit again. `None`: there is no memory for it. The rows alone take 24 bytes each, and one unit of a whole page may have more than
/// 8,192.
pub fn unpack(view: &View<'_>) -> Option<Unit> {
    let notes = view.notes();
    let (side, maps) = if notes.trail.is_region() {
        notes.trail.all()
    } else {
        let count = notes.maps.count();
        let maps = (0..count).filter_map(|index| notes.maps.get(index));
        (
            listed(notes.side.count(), notes.side.rows())?,
            listed(count, maps.map(|homes| homes.map()))?,
        )
    };
    let ranges = notes.source.ranges().map(|(start, end)| start..end);
    let exits = view.exits().map(|way| Exit {
        host: way.host,
        target: i64::from(way.word) * 4,
        stays: way.stays,
    });
    Some(Unit {
        code: listed(view.code.len(), view.code.iter().copied())?,
        used: listed(notes.source.ranges().count(), ranges)?,
        entries: listed(notes.entered.count(), view.entries())?,
        side,
        maps,
        exits: listed(exits.len(), exits)?,
        relocs: listed(view.relocs.len(), view.relocs().flatten())?,
        is_region: notes.trail.is_region(),
        low: listed(notes.low.all().count(), notes.low.all())?,
    })
}

/// These `count` at most, or `None` if there is no memory for as many.
fn listed<T>(count: usize, items: impl Iterator<Item = T>) -> Option<Vec<T>> {
    let mut list = Vec::new();
    list.try_reserve_exact(count).ok()?;
    list.extend(items.take(count));
    Some(list)
}

/// The bytes of a relocation: what it is, where, and a number of 8 bytes.
pub const RELOC: usize = 13;
const GUEST_PC: u8 = 0;

fn reloc_code(reloc: Reloc) -> [u8; RELOC] {
    let (tag, at, value): (u8, u32, i64) = match reloc {
        Reloc::GuestPc { at, add } => (GUEST_PC, at, add),
        Reloc::Known { at, id } => (1, at, id.into()),
        Reloc::Stub { at, id } => (2, at, stub_code(id).into()),
        Reloc::Site { at } => (3, at, 0),
    };
    let mut bytes = [tag; RELOC];
    bytes[1..5].copy_from_slice(&at.to_le_bytes());
    bytes[5..].copy_from_slice(&value.to_le_bytes());
    bytes
}

fn reloc_of(bytes: [u8; RELOC]) -> Option<Reloc> {
    let at = number(&bytes, 1);
    let value = i64::from(number(&bytes, 9).cast_signed()) << 32 | i64::from(number(&bytes, 5));
    Some(match bytes[0] {
        GUEST_PC => Reloc::GuestPc { at, add: value },
        1 => Reloc::Known {
            at,
            id: value.try_into().ok()?,
        },
        2 => Reloc::Stub {
            at,
            id: stub_of(value.try_into().ok()?)?,
        },
        3 => Reloc::Site { at },
        _ => return None,
    })
}

/// The stubs without a number, by their code. A new one goes to the end.
pub const STUBS: [Stub; 24] = [
    Stub::Lookup,
    Stub::Link,
    Stub::Svc,
    Stub::Hvc,
    Stub::Brk,
    Stub::Undefined,
    Stub::Eret,
    Stub::SysRead,
    Stub::SysWrite,
    Stub::Tlbi,
    Stub::Ic,
    Stub::Dc,
    Stub::At,
    Stub::DsbIsh,
    Stub::Wfi,
    Stub::Wfe,
    Stub::Sev,
    Stub::Yield,
    Stub::FloatTrapped,
    Stub::Walk,
    Stub::Moved,
    Stub::Tables,
    Stub::Site,
    Stub::Quick,
];
const OP: u32 = 1 << 16;
const MEM: u32 = 2 << 16;

fn stub_code(stub: Stub) -> u32 {
    match stub {
        Stub::Lookup => 0,
        Stub::Link => 1,
        Stub::Svc => 2,
        Stub::Hvc => 3,
        Stub::Brk => 4,
        Stub::Undefined => 5,
        Stub::Eret => 6,
        Stub::SysRead => 7,
        Stub::SysWrite => 8,
        Stub::Tlbi => 9,
        Stub::Ic => 10,
        Stub::Dc => 11,
        Stub::At => 12,
        Stub::DsbIsh => 13,
        Stub::Wfi => 14,
        Stub::Wfe => 15,
        Stub::Sev => 16,
        Stub::Yield => 17,
        Stub::FloatTrapped => 18,
        Stub::Walk => 19,
        Stub::Moved => 20,
        Stub::Tables => 21,
        Stub::Site => 22,
        Stub::Quick => 23,
        Stub::Op(number) => OP | u32::from(number),
        Stub::Mem(number) => MEM | u32::from(number),
    }
}

fn stub_of(code: u32) -> Option<Stub> {
    let number = code as u16;
    match code & !0xffff {
        0 => STUBS.get(code as usize).copied(),
        OP => Some(Stub::Op(number)),
        MEM => Some(Stub::Mem(number)),
        _ => None,
    }
}
