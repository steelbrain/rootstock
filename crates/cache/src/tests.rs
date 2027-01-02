//! One vCPU's view: what each call does, in the order a runtime makes them.
extern crate std;

use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use unit::notes::{Notes, Ways};
use unit::{
    CALL, EntryPoint, Exit, FlagsAt, Home, JMP, Malformed, MapId, RegisterMap, Reloc, SpaceId,
    Stub, Unit,
};

use super::*;
use crate::area::load_16;
use crate::runs::{Parting, split};

mod between;
mod gives_way;
#[cfg(target_os = "linux")]
mod growth;
mod lines;
mod regions;
mod requests;
mod room;
mod users;

/// Memory for an area, written and read at the same address.
pub(crate) fn area(len: usize) -> Area {
    let write = memory(len);
    // SAFETY: it lives for ever, and nothing else has it.
    unsafe { Area::new(write, write.as_ptr() as u64, len) }.unwrap()
}

/// The areas of a cache's two levels, with `code` bytes for units in each and `tables` for tables. All in one piece of memory: a gate of one
/// level leads to a stub in the other's area, and pieces of their own once in a while are more than 2 GiB from each other.
pub(crate) fn levels(code: usize, tables: usize) -> [Level; 2] {
    let (code, tables) = (code.next_multiple_of(64), tables.next_multiple_of(64));
    let all = memory(2 * (code + tables));
    let part = |from: usize, len: usize| {
        // SAFETY: what is asked for below lies in the memory, one part behind the other.
        let write = unsafe { all.add(from) };
        // SAFETY: it lives for ever, and nothing else has it.
        unsafe { Area::new(write, write.as_ptr() as u64, len) }.unwrap()
    };
    [0, code + tables].map(|from| Level {
        code: part(from, code),
        tables: part(from + code, tables),
    })
}

/// So many bytes, all of them 0, that live for ever.
fn memory(len: usize) -> NonNull<u8> {
    #[repr(C, align(64))]
    #[derive(Clone)]
    struct Line([u8; 64]);
    let memory = Vec::leak(vec![Line([0; 64]); len / 64]);
    NonNull::from(&mut *memory).cast::<u8>()
}

/// Every stub and function at one address in reach of the areas.
pub(crate) struct At(pub(crate) u64);

/// The mark of run 0.
pub(crate) const MARKED: u32 = 0x10_0000;

impl Addresses for At {
    fn gates(&self, _: Ctx) -> Option<Gates> {
        Some(Gates {
            marks: MARKED,
            walk: self.0,
        })
    }
    fn stub(&self, _: Stub, _: Ctx) -> Option<u64> {
        Some(self.0)
    }
    fn known(&self, id: u32, _: Ctx) -> Option<u64> {
        (id == 0).then_some(self.0)
    }
}

/// A vCPU's marks, none of which is set.
pub(crate) fn marks() -> &'static MarkSet {
    let marks: Vec<AtomicU8> = (0..MARKS).map(|_| AtomicU8::new(0)).collect();
    Vec::leak(marks).first_chunk().unwrap()
}

pub(crate) fn read<const N: usize>(host: u64) -> [u8; N] {
    // SAFETY: the tests read only what they placed, from one thread.
    unsafe { (host as *const [u8; N]).read() }
}

/// Where the jump at `host` goes.
pub(crate) fn jump(host: u64) -> u64 {
    assert_eq!(read::<1>(host), [JMP]);
    let distance = i32::from_le_bytes(read(host + 1));
    (host + 5).wrapping_add_signed(distance.into())
}

fn lookup(table: Table, pc: u64) -> Entry {
    let at = (table.at + (pc << 2 & table.mask)) as *mut Entry;
    // SAFETY: inside the table by its mask.
    unsafe { load_16(NonNull::new(at).unwrap()) }
}

/// Two threads that are to do something at about the same time. Each writes its own.
pub(crate) struct Come([Line<AtomicU64>; 2]);

impl Default for Come {
    fn default() -> Come {
        Come([const { Line(AtomicU64::new(0)) }; 2])
    }
}

impl Come {
    /// Waits until the other has come as often. Whoever waits for long leaves its CPU to that one.
    pub(crate) fn meet(&self, me: usize) {
        let n = self.0[me].0.fetch_add(1, Ordering::SeqCst) + 1;
        let mut turns = 0u32;
        while self.0[1 - me].0.load(Ordering::SeqCst) < n {
            turns += 1;
            if turns.is_multiple_of(10_000) {
                std::thread::yield_now();
            } else {
                core::hint::spin_loop();
            }
        }
    }
}

/// Some cycles, others in each round: the two are never at the start at the same time.
pub(crate) fn delay(round: u64) {
    (0..round % 16 * 16).for_each(|n| {
        core::hint::black_box(n);
    });
}

pub(crate) fn only(space: u32) -> RangeInclusive<SpaceId> {
    SpaceId(space)..=SpaceId(space)
}

/// Whether translated code that looks for `pc` goes on by itself.
fn hits(table: Table, pc: u64) -> bool {
    lookup(table, pc).pc == pc
}

const CODE: usize = 4096;
const EL1: Ctx = Ctx::EL1;
const EL0: Ctx = Ctx(0);
const WORDS: [u32; 4096] = [7; 4096];

/// What [`Cache::drop_changed`] reads where nothing has changed.
fn same(_: &Key, _: u32, to: &mut [u32]) -> bool {
    to.copy_from_slice(&WORDS[..to.len()]);
    true
}

pub(crate) struct Bench {
    pub(crate) cache: Cache,
    pub(crate) at: At,
}

pub(crate) fn bench() -> Bench {
    bench_of(CODE)
}

/// Where who has found what is kept, for vCPUs that have come from nowhere. 0 and 1 are in space 5.
fn marking() -> (Bench, [&'static MarkSet; 3]) {
    marking_in(bench())
}

pub(crate) fn marking_in(mut b: Bench) -> (Bench, [&'static MarkSet; 3]) {
    let sets = [(); 3].map(|()| marks());
    b.cache = b.cache.marking(sets.into());
    for cpu in 0..2 {
        b.cache.quiet(cpu);
        b.cache.go_to(cpu, SpaceId(5));
    }
    (b, sets)
}

/// With `code` bytes for the units of each level.
pub(crate) fn bench_of(code: usize) -> Bench {
    let [user, kernel] = levels(code, 4096);
    let at = At(user.code.run(0));
    Bench {
        // One that runs, and two whose tables stay in use while it does.
        cache: Cache::new(user, kernel, 3, 16),
        at,
    }
}

/// Two words, `word` and the next, that jump `target` bytes from the page's start.
pub(crate) fn image(unit: &Unit) -> Image {
    Image::new(unit, &WORDS).unwrap()
}

fn images(units: &[Unit]) -> Vec<Image> {
    units.iter().map(image).collect()
}

pub(crate) fn piece(word: u32, target: i64) -> Unit {
    let row = Row {
        host: 0,
        word,
        len: 1,
        flags: FlagsAt::Saved,
        map: MapId::PLAN,
        commit: 0,
        enter: false,
    };
    Unit {
        code: vec![0x90, 0x90, 0x90, JMP, 0, 0, 0, 0],
        used: core::iter::once(word..word + 2).collect(),
        entries: vec![EntryPoint { word, host: 0 }],
        side: vec![
            row,
            Row {
                host: 3,
                word: word + 1,
                ..row
            },
        ],
        exits: vec![Exit {
            host: 3,
            target,
            stays: false,
        }],
        ..Unit::default()
    }
}

pub(crate) const fn key(frame: u64, va_page: u64) -> Key {
    Key {
        frame,
        va_page,
        ctx: EL0,
    }
}

/// For a vCPU whose tables lead to every page that it is asked about.
fn all(pages: &mut [Asked]) {
    pages
        .iter_mut()
        .for_each(|page| page.found = Some(Mapping::PAGE));
}

pub(crate) const EVERYWHERE: RangeInclusive<u64> = 0..=u64::MAX;

impl Bench {
    /// Whether a `dsb` waits for nobody, if all vCPUs are in code.
    fn let_go(&self, moment: Moment) -> bool {
        (0..3).for_each(|cpu| self.cache.go_in(cpu));
        let has = self.cache.let_go(moment);
        (0..3).for_each(|cpu| self.cache.come_out(cpu));
        has
    }

    /// What a walk begun now finds.
    pub(crate) fn find(&self, key: &Key, word: u32) -> Option<Found> {
        self.cache.find(0, key, word, self.cache.now(), all)
    }

    /// As if the digest had come with the page's last unit.
    fn set_digest(&self, key: &Key, digest: PageDigest) {
        let inner = self.cache.inner.lock();
        inner.code_at(key).unwrap().set_digest(Some(digest));
    }

    /// The bytes of a frame change, and someone comes there who sees that.
    pub(crate) fn change(&self, frame: u64) {
        self.cache.drop_frame(frame);
        self.cache.compare(frame, self.cache.now(), &[]);
    }

    pub(crate) fn place(&self, key: Key, unit: &Unit) -> Result<Found, PlaceError> {
        self.cache
            .place(key, self.cache.now(), None, &image(unit), &self.at)?;
        Ok(self.find(&key, unit.entries[0].word).unwrap())
    }

    fn origin(&self, host: u64) -> Option<Origin> {
        // SAFETY: no other thread frees units meanwhile, or this one is vCPU 0 and is in the unit.
        unsafe { self.cache.origin(host) }
    }

    pub(crate) fn follow(&self, exit: ExitId) -> Option<(u64, Option<Found>)> {
        // SAFETY: as in `origin`.
        unsafe { self.cache.follow(0, exit) }
    }

    fn follow_in(&self, table: Table, pc: u64) -> Option<Found> {
        // SAFETY: as in `origin`.
        unsafe { self.cache.follow_in(0, table, pc) }
    }

    fn table(&self) -> Table {
        self.cache.table(EL0).unwrap()
    }

    /// Where an answer of [`Bench::origin`] is right now, if it still is.
    fn still(&self, known: &Origin) -> Option<u64> {
        // SAFETY: as there.
        let still = unsafe { self.cache.still(known.unit, known.row.word) };
        assert_eq!(self.cache.is_still(known.unit), still.is_some());
        still.map(|(_, pc)| pc)
    }

    /// The exit whose stub the unit's jump goes to.
    fn asked(&self, found: Found) -> ExitId {
        let stub = jump(found.host + 3);
        assert_eq!(read::<1>(stub), [CALL]);
        let distance = i32::from_le_bytes(read(stub + 1));
        let behind = stub + 5;
        assert_eq!(behind.wrapping_add_signed(distance.into()), self.at.0);
        ExitId(behind)
    }
}

pub(crate) const A: u64 = 0x10000;
pub(crate) const B: u64 = 0x20000;

#[test]
fn a_unit_is_found_by_the_words_it_can_be_entered_at() {
    let b = bench();
    let found = b.place(key(1, A), &piece(4, 0)).unwrap();
    assert_eq!(found.pc, A + 16);
    assert_eq!(b.find(&key(1, A), 5), None);
    for other in [
        key(2, A),
        key(1, B),
        Key {
            ctx: EL1,
            ..key(1, A)
        },
    ] {
        assert_eq!(b.find(&other, 4), None);
    }
}

/// `words` words from `word` on, each of which is an entry: a multiple of four, as the address of the jump behind them is aligned.
fn all_entries(word: u32, words: u32) -> Unit {
    let mut unit = piece(word, 0);
    let row = unit.side[0];
    unit.code = vec![0x90; words as usize + 3];
    unit.code.extend([JMP, 0, 0, 0, 0]);
    unit.used = core::iter::once(word..word + words).collect();
    let entries = (0..words).map(|n| EntryPoint {
        word: word + n,
        host: n,
    });
    unit.entries = entries.collect();
    let rows = unit.entries.iter().map(|entry| Row {
        host: entry.host,
        word: entry.word,
        enter: true,
        ..row
    });
    unit.side = rows.collect();
    unit.exits[0].host = words + 3;
    unit
}

#[cfg(not(feature = "orders"))]
#[test]
fn an_entry_is_found_by_its_unit_and_listed_once_something_leads_there() {
    let b = bench();
    let page = key(1, A);
    let unit = b.place(page, &all_entries(8, 12)).unwrap().unit;
    let entries = || b.cache.inner.lock().pages[&page].starts.len();
    assert_eq!(entries(), 1);
    let first = b.find(&page, 8).unwrap();
    for word in 0..32 {
        let found = b.find(&page, word);
        let is_its = (8..20).contains(&word);
        assert_eq!(
            found.map(|found| found.unit),
            is_its.then_some(unit),
            "{word}"
        );
        if let Some(found) = found {
            let there = (first.host + u64::from(word - 8), page.pc(word));
            assert_eq!((found.host, found.pc), there);
        }
    }
    assert_eq!(entries(), 1, "to look is not to lead");
    // One that is there already is made for nothing.
    let more = images(&[all_entries(12, 4)]);
    assert!(b.cache.place_more(page, b.cache.now(), &more, &b.at));
    assert_eq!(b.cache.tally().units, 1);
    let table = b.cache.table(page.ctx).unwrap();
    let to = b.find(&page, 13).unwrap();
    for _ in 0..2 {
        assert!(b.cache.enter(table, to));
        assert_eq!(entries(), 2);
    }
    b.cache.assert_books(&b.at);
    // As the page falls asleep nothing leads there any more.
    b.cache.inner.lock().sleep(&page);
    assert_eq!(entries(), 1);
    b.cache.inner.lock().wake(&page);
    let to = b.find(&page, 13).unwrap();
    assert!(b.cache.enter(table, to));
    assert_eq!(entries(), 2);
    b.cache.assert_books(&b.at);
    // And it goes with its unit.
    b.cache.drop_frame(page.frame);
    assert_eq!(b.find(&page, 13), None);
    b.cache.assert_books(&b.at);
}

#[test]
fn a_page_with_many_entries_for_each_word_goes_before_it_gets_more() {
    const WORDS: u32 = 1024;
    let b = bench_of(1 << 20);
    let page = key(1, A);
    let most = MOST_STARTS as u32 / WORDS;
    let entries = || b.cache.inner.lock().pages[&page].starts.len() as u32;
    for n in 0..most {
        b.place(page, &all_entries(n, WORDS)).unwrap();
        assert_eq!(entries(), n * WORDS + 1, "only the first");
        // Somebody comes to each word.
        let mut inner = b.cache.inner.lock();
        let slot = *slots_of(&inner.pages[&page].starts).last().unwrap();
        (n..n + WORDS).for_each(|word| inner.list(&page, slot, page.pc(word)));
    }
    assert_eq!(entries(), MOST_STARTS as u32);
    // Of those that nobody has asked for, none.
    let more = images(&[all_entries(2 * WORDS, WORDS)]);
    assert!(!b.cache.place_more(page, b.cache.now(), &more, &b.at));
    let last = b.place(page, &all_entries(most, WORDS)).unwrap();
    assert_eq!((entries(), last.pc), (1, page.pc(most)));
    assert_eq!(b.find(&page, 0), None);
    assert_eq!(b.cache.tally().gone_for_notes, u64::from(most));
    assert!(b.cache.place_more(page, b.cache.now(), &more, &b.at));
    assert_eq!(entries(), 2);
}

/// Of words 4 to 5, 8 to 9 and 5 to 6. The last of each is in a row that can be entered.
fn ways_in(b: &Bench, page: Key) -> [Found; 3] {
    [4, 8, 5].map(|word| b.place(page, &with_way_in(word)).unwrap())
}

fn with_way_in(word: u32) -> Unit {
    let mut unit = piece(word, 0);
    unit.side[1].enter = true;
    unit.side[1].commit = 5;
    unit
}

/// The row for vCPU 0 to come back to at a word where no unit begins.
fn way_back(b: &Bench, page: &Key, word: u32) -> Option<(Middle, Origin)> {
    match b
        .cache
        .find_back(0, page, word, b.cache.now(), &mut Looks(all))?
    {
        WayBack::Entry(found) => panic!("{found:?}"),
        // SAFETY: no other thread frees units meanwhile.
        WayBack::Near(near) => unsafe { b.cache.row_near(&near, word) },
    }
}

fn again(b: &Bench, place: &Middle) -> Option<Origin> {
    // SAFETY: as before.
    let may = unsafe { b.cache.again(0, place) };
    may.then(|| b.origin(place.start).unwrap())
}

#[test]
fn whoever_comes_back_to_a_word_goes_on_in_a_unit_that_has_it() {
    let b = bench();
    let page = key(1, A);
    let [first, second, last] = ways_in(&b, page);
    let row = |word| {
        let (_, row) = way_back(&b, &page, word)?;
        Some((row.start, row.pc, row.row.word))
    };
    assert_eq!(row(9), Some((second.host + 3, A + 36, 9)));
    assert_eq!(row(6), Some((last.host + 3, A + 24, 6)));
    // A unit begins there.
    let back = |word| {
        b.cache
            .find_back(0, &page, word, b.cache.now(), &mut Looks(all))
    };
    assert_eq!(back(4), Some(WayBack::Entry(first)));
    assert_eq!(back(5), Some(WayBack::Entry(last)));
    // None has it, or none in a row to enter.
    assert_eq!(row(7), None);
    b.place(page, &piece(12, 0)).unwrap();
    assert_eq!(row(13), None);
    assert_eq!(b.cache.tally().returns, [2, 0, 2, 0]);
    // Nor does code come there by itself.
    assert_eq!(b.find(&page, 9), None);
}

/// What never ran stands behind the rest of a unit, so words are out of order.
#[test]
fn whoever_comes_back_to_a_word_behind_a_later_one_goes_on_there() {
    let b = bench();
    let page = key(1, A);
    let mut unit = piece(4, 0);
    let last = unit.side[1];
    unit.used = core::iter::once(4..8).collect();
    unit.side = [(0, 4), (1, 7), (2, 5), (3, 6)]
        .map(|(host, word)| Row {
            host,
            word,
            commit: 5,
            enter: word != 6,
            ..last
        })
        .to_vec();
    let far = b.place(page, &unit).unwrap();
    let (place, row) = way_back(&b, &page, 5).unwrap();
    assert_eq!((row.start, row.pc), (far.host + 2, A + 20));
    assert_eq!(b.cache.tally().returns, [0, 0, 0, 1]);
    assert_eq!(again(&b, &place).as_ref(), Some(&row));
    // SAFETY: no other thread frees units meanwhile.
    assert_eq!(unsafe { b.cache.left_at(&row) }, Some(place));
    // Nobody may go on there.
    assert_eq!(way_back(&b, &page, 6), None);
    // Whose unit it is, is known behind many others too.
    for _ in 0..5 {
        b.place(page, &piece(4, 0)).unwrap();
    }
    // SAFETY: as before.
    assert_eq!(unsafe { b.cache.left_at(&row) }, Some(place));
}

#[test]
fn a_row_that_was_left_is_the_one_that_a_search_finds() {
    let b = bench();
    let page = key(1, A);
    let [first, second, last] = ways_in(&b, page);
    // SAFETY: as before.
    let left = |host| unsafe { b.cache.left_at(&b.origin(host).unwrap()) };
    for (unit, word) in [(second, 9), (last, 6)] {
        let (place, row) = way_back(&b, &page, word).unwrap();
        assert_eq!(left(row.start), Some(place));
        // An entry is found by itself.
        assert_eq!(left(unit.host), None);
    }
    // Another unit is the nearer one to its word.
    let place = left(first.host + 3).unwrap();
    assert_eq!(again(&b, &place).unwrap().start, first.host + 3);
    // A row where nobody may go on, and one of a unit that is gone.
    let closed = b.place(page, &piece(12, 0)).unwrap();
    assert_eq!(left(closed.host + 3), None);
    b.change(1);
    assert_eq!(left(first.host + 3), None);
    assert_eq!(again(&b, &place), None);
}

/// Between an interrupt and the way back its program may have lost the page, or another one runs.
#[test]
fn a_row_is_a_way_in_only_where_an_entry_of_its_page_is_one() {
    let nowhere = |pages: &mut [Asked]| pages.iter_mut().for_each(|page| page.found = None);
    let (b, _) = marking();
    let page = key(1, A);
    let lost = || {
        let since = b.cache.now();
        let back = b.cache.find_back(0, &page, 9, since, &mut Looks(nowhere));
        back.is_none()
    };
    ways_in(&b, page);
    let (place, row) = way_back(&b, &page, 9).unwrap();
    assert_eq!(again(&b, &place).as_ref(), Some(&row));
    // Another way that FPCR can be, another level, another address, and another frame, which has a unit at that address too.
    let ctx = Ctx::FP_ONE_NAN;
    let others = [
        Key { ctx, ..page },
        Key { ctx: EL1, ..page },
        key(1, B),
        key(2, A),
    ];
    for other in others {
        assert_eq!(way_back(&b, &other, 9), None);
        ways_in(&b, other);
        let (its, row) = way_back(&b, &other, 9).unwrap();
        assert_eq!(row.key, other);
        assert_eq!(again(&b, &its), Some(row));
    }
    // The page of the first is still the vCPU's own.
    assert_eq!(again(&b, &place), Some(row));
    // Another address space, whose tables lead nowhere.
    b.cache.quiet(0);
    b.cache.go_to(0, SpaceId(6));
    assert_eq!(again(&b, &place), None);
    assert!(lost());
    b.cache.quiet(0);
    b.cache.go_to(0, SpaceId(5));
    assert!(way_back(&b, &page, 9).is_some());
    assert!(again(&b, &place).is_some());
    // A mapping that went, and other words.
    b.cache.unmark(None, A..=A);
    assert_eq!(again(&b, &place), None);
    assert!(lost());
    assert!(way_back(&b, &page, 9).is_some());
    b.change(1);
    assert_eq!(again(&b, &place), None);
    assert_eq!(way_back(&b, &page, 9), None);
}

/// Everything is where it was, but the ARM code is another.
#[test]
fn a_vcpu_goes_on_only_in_the_very_unit_that_it_remembers() {
    let b = bench();
    let page = key(1, A);
    let before = ways_in(&b, page);
    let (place, row) = way_back(&b, &page, 9).unwrap();
    b.change(1);
    assert_eq!(again(&b, &place), None);
    b.cache.quiet(0);
    // This one takes its own memory before that of the others is free.
    b.place(key(9, B), &piece(0, 0)).unwrap();
    let now = ways_in(&b, page);
    let hosts = |found: [Found; 3]| found.map(|found| (found.pc, found.host));
    assert_eq!(hosts(before), hosts(now), "the same memory");
    let (new, its) = way_back(&b, &page, 9).unwrap();
    assert_eq!((its.start, its.pc), (row.start, row.pc));
    assert_eq!(again(&b, &place), None);
    assert_eq!(again(&b, &new).as_ref(), Some(&its));

    // The page stays, but for this unit: the second time that it is met it goes.
    let first = b.origin(now[1].host).unwrap();
    assert!(!b.cache.met(&first) && b.cache.met(&first));
    assert_eq!(again(&b, &new), None, "though its memory is still there");
    assert!(again(&b, &way_back(&b, &page, 6).unwrap().0).is_some());
    b.cache.quiet(0);
    // Others that are entered there, now in its slot, now in its memory, and now in both. What is freed last is used first.
    let mut seen = [[false; 2]; 2];
    for round in 0..12 {
        if round % 3 == 2 {
            b.place(key(9 + round, B), &piece(4, 0)).unwrap();
        }
        let last = b.place(page, &with_way_in(8)).unwrap();
        assert_eq!(again(&b, &new), None, "round {round}");
        let is_same = [last.unit.slot == now[1].unit.slot, last.host == now[1].host];
        seen[usize::from(is_same[0])][usize::from(is_same[1])] = true;
        assert!(b.cache.met(&b.origin(last.host).unwrap()));
        b.cache.quiet(0);
    }
    assert!(seen[0][1] && seen[1][1], "{seen:?}");
}

#[test]
fn relocations_get_the_address_the_unit_is_at() {
    let b = bench();
    let mut unit = piece(0, 0);
    unit.code.extend([0; 16]);
    unit.relocs = vec![
        Reloc::GuestPc { at: 8, add: -4 },
        Reloc::Stub {
            at: 16,
            id: Stub::Svc,
        },
        Reloc::Known { at: 20, id: 0 },
    ];
    b.place(key(9, B), &piece(0, 0)).unwrap();
    let host = b.place(key(1, A), &unit).unwrap().host;
    assert_eq!(u64::from_le_bytes(read(host + 8)), A - 4);
    for at in [16, 20] {
        let distance = i32::from_le_bytes(read(host + at));
        assert_eq!((host + at + 4).wrapping_add_signed(distance.into()), b.at.0);
    }
    unit.relocs[2] = Reloc::Known { at: 20, id: 1 };
    assert_eq!(b.place(key(1, B), &unit), Err(PlaceError::OutOfReach));
    let far = At(b.at.0 ^ 1 << 40);
    let (key, unit) = (key(1, B), image(&piece(0, 0)));
    let placed = b.cache.place(key, b.cache.now(), None, &unit, &far);
    assert_eq!(placed, Err(PlaceError::OutOfReach));
}

#[test]
fn a_vcpu_stops_once_at_the_jump_behind_a_stubs_call_and_the_code_is_as_it_was() {
    let b = bench();
    let mut unit = piece(0, 0);
    unit.code.extend(unit::CALL_NEXT);
    unit.code.extend([0; 4]);
    let id = Stub::Svc;
    unit.relocs = vec![Reloc::Stub { at: 14, id }];
    let unit = b.place(key(1, A), &unit).unwrap();
    let there = |host| u8::from_le_bytes(read(host));
    let jump = unit.host + 13;
    b.cache.stop_at_jumps(unit.unit);
    assert_eq!(there(jump), INT3);
    assert_eq!(b.cache.look_over_all(&b.at), None);
    // SAFETY: this thread alone uses the cache, and hasn't been quiet since it placed the unit.
    let pass = |host| unsafe { b.cache.pass_jump(host) };
    assert!(!pass(unit.host + 3), "the unit's exit");
    assert!(pass(jump));
    assert_eq!(there(jump), JMP);
    assert!(pass(jump), "another vCPU had the old byte at hand");
    assert_eq!(b.cache.look_over_all(&b.at), None);
}

#[test]
fn a_link_is_cut_when_its_target_goes() {
    let b = bench();
    let from = b.place(key(1, A), &piece(0, (B - A) as i64)).unwrap();
    let to = b.place(key(2, B), &piece(0, 0)).unwrap();
    let exit = b.asked(from);
    assert_eq!(b.follow(exit).unwrap().0, B);
    assert!(b.cache.link(exit, to));
    assert_eq!(jump(from.host + 3), to.host);
    b.change(2);
    assert_eq!(b.asked(from), exit);
    assert!(!b.cache.link(exit, to));
}

#[test]
fn units_that_nobody_asked_for_are_placed_with_the_first_and_linked_to_one_another() {
    let b = bench();
    let (page, elsewhere) = (key(1, A), key(2, B));
    let more = |key, since, units: &[Unit]| b.cache.place_more(key, since, &images(units), &b.at);
    let since = b.cache.now();
    assert!(b.cache.is_new(&page));
    let first = b.place(page, &piece(0, 16)).unwrap();
    assert!(!b.cache.is_new(&page));
    let mut both = piece(8, 0);
    both.entries.push(EntryPoint { word: 9, host: 3 });
    let units = [
        piece(4, (B - A) as i64),
        // There is one for its entry.
        piece(0, 0),
        both,
        piece(9, 0),
        // To a word that has no unit.
        piece(6, 60),
    ];
    assert!(more(page, since, &units));
    b.cache.link_page(&page);
    let [second, third, last] = [4, 8, 6].map(|word| b.find(&page, word).unwrap());
    assert_eq!(b.cache.tally().units, 4);
    assert_eq!(jump(first.host + 3), second.host);
    assert_eq!(jump(third.host + 3), first.host);
    assert_eq!(b.follow(b.asked(second)).unwrap().0, B);
    b.asked(last);

    // It gets no more once it has changed, fell asleep or went, and one that is not there gets none.
    assert!(!more(elsewhere, since, &units));
    b.cache.unmark(None, A..=A);
    assert!(!more(page, b.cache.now(), &units));
    b.cache.link_page(&page);
    b.find(&page, 0).unwrap();
    assert!(!more(page, since, &units), "a walk from before");
    assert!(more(page, b.cache.now(), &units));
    b.change(1);
    assert!(!more(page, b.cache.now(), &units));
}

#[test]
fn a_page_is_linked_to_what_is_there_of_its_run_and_to_nothing_else() {
    let to = |va: u64, word: i64| (va - A) as i64 + word * 4;
    // What is there: a page, one of its run, one of another run, of another context, asleep, changed.
    for case in 0..6 {
        let b = if [1, 2].contains(&case) {
            marking().0
        } else {
            bench()
        };
        let va = if case == 2 { A + (1 << 25) } else { B };
        let mut target = key(2, va);
        if case == 3 {
            target.ctx = Ctx::TBI;
        }
        let there = b.place(target, &piece(4, 0)).unwrap();
        match case {
            4 => drop(b.cache.unmark(None, va..=va)),
            5 => drop(b.cache.drop_frame(2)),
            _ => {}
        }
        let page = key(1, A);
        let from = b.place(page, &piece(0, to(va, 4))).unwrap();
        let beside = b.place(page, &piece(2, to(va, 5))).unwrap();
        b.cache.link_page(&page);
        b.asked(beside);
        match case {
            0 => {
                assert_eq!(jump(from.host + 3), there.host);
                b.cache.unmark(None, va..=va);
                b.asked(from);
            }
            1 => assert_ne!(read::<1>(jump(from.host + 3)), [0xb8]),
            _ => drop(b.asked(from)),
        }
    }
}

#[test]
fn a_unit_that_is_written_for_nothing_gives_its_room_back() {
    let b = bench();
    let page = key(1, A);
    let taken = |b: &Bench| b.cache.tally().code[0];
    b.place(page, &piece(0, 0)).unwrap();
    let (unit, before, since) = (image(&piece(4, 0)), taken(&b), b.cache.now());
    let more = |since, units: &[Image]| b.cache.place_more(page, since, units, &b.at);

    // Another vCPU was quicker with the same.
    assert!(more(since, &images(&[piece(0, 0)])));
    assert_eq!(taken(&b), before);
    // The page changed since it was read.
    b.cache.drop_frame(1);
    assert!(!more(since, core::slice::from_ref(&unit)));
    let late = b.cache.place(page, since, None, &unit, &b.at);
    assert_eq!(late, Err(PlaceError::Overtaken));
    assert_eq!(taken(&b), before);
    // Something that it calls is too far away.
    let (since, far) = (b.cache.now(), At(1));
    b.cache.compare(1, since, &[]);
    let placed = b.cache.place(key(2, B), since, None, &unit, &far);
    assert_eq!(placed, Err(PlaceError::OutOfReach));
    b.cache.quiet(0);
    while b.cache.reclaim(&mut b.cache.inner.lock()) {}
    assert_eq!((taken(&b), b.cache.tally().units), (0, 0));
}

#[test]
fn units_that_nobody_asked_for_take_no_room_that_others_will_need() {
    let b = bench();
    let page = key(1, A);
    b.place(page, &piece(0, 0)).unwrap();
    let units: Vec<Unit> = (1..100).map(|n| piece(n * 2, 0)).collect();
    assert!(
        !b.cache
            .place_more(page, b.cache.now(), &images(&units), &b.at)
    );
    let Tally {
        units,
        code,
        gone_for_code,
        ..
    } = b.cache.tally();
    assert_eq!(
        (code[0], units, gone_for_code),
        (CODE as u64 / 4 * 3, 48, 0)
    );
}

#[test]
fn a_page_whose_address_was_dropped_is_reached_only_by_a_new_walk() {
    type Act = fn(&Cache) -> Moment;
    let cases: [Act; 3] = [
        |c| c.unmark(Some(&only(5)), B..=B),
        |c| c.unmark(None, B..=B),
        |c| c.forget(None, only(5), EVERYWHERE),
    ];
    for (case, act) in cases.into_iter().enumerate() {
        let b = bench();
        b.cache.quiet(0);
        let table = b.table();
        // One of another page goes to the first word of this one, whose units go to each other.
        let far = piece(0, B.wrapping_sub(A).cast_signed());
        let from = b.place(key(1, A), &far).unwrap();
        let to = b.place(key(2, B), &piece(0, 8)).unwrap();
        let near = b.place(key(2, B), &piece(2, 0)).unwrap();
        for (exit, to) in [(from, to), (to, near), (near, to)] {
            assert!(b.cache.link(b.asked(exit), to));
        }
        assert!(b.cache.enter(table, to));

        let first = b.cache.now();
        let moment = act(&b.cache);
        assert!(!b.cache.passed(moment), "case {case}: vCPU 0 may be in it");
        let between = b.cache.now();
        let same = act(&b.cache) == moment;
        assert!(same, "case {case}: nothing new to wait for");
        let of_it = |inner: &Inner| inner.places.all.iter().filter(|page| page.1 == 2).count();
        assert_eq!(
            of_it(&b.cache.inner.lock()),
            0,
            "case {case}: a drop passes it by"
        );
        assert_eq!(b.cache.look_up(table, to.pc), None, "case {case}");
        let exit = b.asked(from);
        assert_eq!(jump(to.host + 3), near.host, "case {case}: of one page");

        for since in [first, between] {
            assert_eq!(
                b.cache.find(0, &key(2, B), 0, since, all),
                None,
                "case {case}"
            );
        }
        assert!(!b.cache.enter(table, to) && !b.cache.link(exit, to));
        let again = b.find(&key(2, B), 0).unwrap();
        assert_eq!((again.host, again.pc), (to.host, to.pc), "case {case}");
        assert!(!b.cache.enter(table, to), "case {case}: found before");
        let table = b.table();
        assert!(b.cache.enter(table, again) && b.cache.link(b.asked(from), again));
        assert!(b.cache.find(0, &key(2, B), 0, first, all).is_some());

        let next = act(&b.cache);
        assert!(next > moment, "case {case}: it was reached again");
        b.asked(from);
        b.cache.quiet(0);
        assert!(b.cache.passed(next));
        b.change(2);
        assert_eq!(b.find(&key(2, B), 0), None, "case {case}");
    }
}

/// Where the gate at `host` leads, the ARM address it is for, and the number of its page, if it asks for a mark.
fn gate(host: u64) -> (u64, u64, Option<u32>) {
    let [0x80, 0xbd, f0, f1, f2, f3, 0, 0x0f, jump, to @ ..] = read::<13>(host) else {
        panic!("no gate");
    };
    let to = (host + 13).wrapping_add_signed(i32::from_le_bytes(to).into());
    // One in front of a unit is open to what follows, and its other part is where it jumps to if it is shut.
    let (open, shut) = match jump {
        0x84 => (host + 13, to),
        0x85 => (to, host + 13),
        _ => panic!("no gate"),
    };
    assert_eq!(read(shut), [0x48, 0xb8]);
    let byte = u32::from_le_bytes([f0, f1, f2, f3]);
    let pc = u64::from_le_bytes(read(shut + 2));
    (open, pc, byte.checked_sub(MARKED))
}

/// An address in another table's part than [`A`] and [`B`].
const FAR: u64 = 4 << 25;

#[test]
fn a_page_is_for_each_vcpu_that_has_walked_to_it_since_the_last_tlbi() {
    let (b, marks) = marking();
    let has = |cpu: usize, n: u32| marks[cpu][n as usize].load(Ordering::SeqCst) != 0;
    // SAFETY: no unit is freed here.
    let follow = |cpu, exit| unsafe { b.cache.follow(cpu, exit) }.unwrap().1;
    // SAFETY: the same.
    let follow_in = |cpu, table| unsafe { b.cache.follow_in(cpu, table, B) };
    let find = |cpu| b.cache.find(cpu, &key(2, B), 0, b.cache.now(), all);

    // From elsewhere it is told of by its run's number, and a jump from a page beside it asks for nothing.
    let far = piece(0, B.wrapping_sub(FAR).cast_signed());
    let from = b.place(key(1, FAR), &far).unwrap();
    let to = b.place(key(2, B), &piece(0, 8)).unwrap();
    let beside = b.place(key(3, A), &piece(0, (B - A) as i64)).unwrap();
    let exit = b.asked(from);
    assert!(b.cache.link(exit, to) && b.cache.link(b.asked(beside), to));
    assert_eq!(jump(beside.host + 3), to.host);
    let its_gate = jump(from.host + 3);
    assert_eq!(gate(its_gate), (to.host, B, Some(1)));
    let table = b.table();
    assert!(b.cache.enter(table, to));
    assert_eq!(b.cache.look_up(table, B), Some(its_gate));

    // The vCPU that made them has found them. The others have to walk, however they come: to the page they want, and to
    // the one beside it.
    assert_eq!([0, 1].map(|cpu| has(cpu, 1)), [true, false]);
    assert_eq!(follow(0, exit), Some(to));
    assert_eq!((follow(1, exit), follow_in(1, table)), (None, None));
    let mut asked = vec![];
    let found = b.cache.find(1, &key(2, B), 0, b.cache.now(), |pages| {
        asked.extend(pages.iter().map(|page| page.key.va_page));
        all(pages);
    });
    assert_eq!((found, asked), (Some(to), vec![B, A]));
    assert_eq!((follow(1, exit), follow_in(1, table)), (Some(to), Some(to)));

    // A TLBI of one vCPU alone.
    b.cache.forget(Some(0), only(5), B..=B);
    assert_eq!([0, 1].map(|cpu| has(cpu, 1)), [false, true]);
    assert!(has(0, 0), "another run's stays");
    assert_eq!((follow(0, exit), follow(1, exit)), (None, Some(to)));
    let gone = b.cache.find(0, &key(2, B), 0, b.cache.now(), |_| {});
    assert_eq!(gone, None, "its tables lead elsewhere");
    assert_eq!(find(0), Some(to));

    // And of all, for another space, and for theirs: whatever leads there stays, and is shut until each has walked again.
    (0..2).for_each(|cpu| b.cache.quiet(cpu));
    let others = b.cache.unmark(Some(&only(6)), B..=B);
    assert!(b.let_go(others) && has(0, 1) && has(1, 1));
    let moment = b.cache.unmark(Some(&only(5)), B..=B);
    assert_eq!([0, 1].map(|cpu| has(cpu, 1)), [false, false]);
    assert_eq!(
        (jump(from.host + 3), jump(beside.host + 3)),
        (its_gate, to.host)
    );
    assert_eq!(b.cache.look_up(table, B), Some(its_gate));
    assert_eq!((follow(0, exit), follow_in(1, table)), (None, None));
    // Another, for the page beside it, finds no mark, and has the same vCPUs to wait for.
    b.cache.quiet(0);
    let again = b.cache.unmark(Some(&only(5)), A..=A);
    assert!(!b.let_go(moment) && !b.let_go(again));
    (0..2).for_each(|cpu| b.cache.quiet(cpu));
    assert!(b.let_go(moment) && b.let_go(again));
    assert_eq!(find(1), Some(to));
    assert_eq!([0, 1].map(|cpu| has(cpu, 1)), [false, true]);
    let tally = b.cache.tally();
    assert_eq!((tally.slept, tally.marked, tally.unmarked), (0, 5, 1));
}

/// Two pages whose first words have the place of [`A`]'s in the first table, and one place in the second.
const OTHERS: [u64; 2] = [A + (1 << 21), A + (1 << 35) + (1 << 21)];

#[test]
fn the_second_table_has_units_before_anybody_comes_and_what_others_push_out_of_the_first() {
    let mut b = bench();
    b.cache = b.cache.backed(16);
    let (b, _) = marking_in(b);
    let table = b.table();
    let both = |pc| {
        [
            b.cache.look_up(table, pc),
            b.cache.look_up_second(table, pc),
        ]
    };
    let gate_of = |pc| b.cache.look_up_second(table, pc).map(|host| gate(host).0);

    // The first unit of a page comes before its run, and has its gate from whoever goes there first.
    let first = b.place(key(1, A), &piece(0, 0)).unwrap();
    assert_eq!(both(A), [None; 2]);
    assert!(b.cache.enter(table, first));
    let [way, second] = both(A);
    assert_eq!((way, gate_of(A)), (second, Some(first.host)));

    // The next ones have theirs from the start, and are found by it, but nobody has gone there.
    let next = b.place(key(1, A), &piece(1, 0)).unwrap();
    assert_eq!(both(A + 4)[0], None);
    assert_eq!(gate_of(A + 4), Some(next.host));

    // One pushes the other out of the first table alone.
    let far = b.place(key(2, OTHERS[0]), &piece(0, 0)).unwrap();
    assert!(b.cache.enter(table, far));
    assert_eq!(both(A), [None, way]);
    assert_eq!(gate_of(OTHERS[0]), Some(far.host));

    // Who wants a place that is taken gets it by coming, and not before.
    b.place(key(3, OTHERS[1]), &piece(1, 0)).unwrap();
    let late = b.place(key(3, OTHERS[1]), &piece(0, 0)).unwrap();
    assert_eq!(gate_of(OTHERS[1]), None);
    assert_eq!(gate_of(OTHERS[0]), Some(far.host));
    assert!(b.cache.enter(table, late));
    assert_eq!(gate_of(OTHERS[1]), Some(late.host));
    assert_eq!(gate_of(OTHERS[0]), None);

    // What goes, or sleeps, is in neither.
    b.cache.drop_frame(1);
    assert_eq!([both(A), both(A + 4)], [[None; 2]; 2]);
    assert_eq!(gate_of(OTHERS[1]), Some(late.host));
    // EL1 has none: the first entry of its own stands for it.
    let kernel = b.cache.table(EL1).unwrap();
    assert_eq!((kernel.second, kernel.second_mask), (kernel.at, 0));
}

/// A vCPU walks without a lock, so others do what they want meanwhile.
#[test]
fn a_vcpu_that_a_tlbi_overtakes_on_its_walk_walks_again() {
    type Act = fn(&Bench) -> Moment;
    let of_the_page: Act = |b| b.cache.unmark(Some(&only(5)), B..=B);
    let of_the_space: Act = |b| b.cache.forget(None, only(5), EVERYWHERE);
    let of_its_own: Act = |b| b.cache.forget(Some(1), only(5), B..=B);
    let begin = || {
        let (b, marks) = marking();
        let to = [key(2, B), key(3, A)].map(|key| b.place(key, &piece(0, 0)).unwrap());
        (b, marks[1], to)
    };
    for act in [of_the_page, of_the_space, of_its_own] {
        // Its tables lead elsewhere from then on.
        let (b, marks, [to, _]) = begin();
        let mut walks = 0;
        let found = b.cache.find(1, &key(2, B), 0, b.cache.now(), |pages| {
            let is_first = pages[0].key.va_page == B;
            walks += usize::from(is_first);
            if walks == 1 {
                all(pages);
                if is_first {
                    act(&b);
                }
            }
        });
        assert_eq!((found, walks), (None, 2));
        assert_eq!(marks[0].load(Ordering::SeqCst), 0);

        // They don't, but it happens again and again. In the end nobody gets in between.
        let mut walks = 0;
        let found = b.cache.find(1, &key(2, B), 0, b.cache.now(), |pages| {
            if pages[0].key.va_page == B {
                walks += 1;
                if walks < 4 {
                    act(&b);
                }
            }
            all(pages);
        });
        assert_eq!((found, walks), (Some(to), 4));
        assert_eq!(marks[0].load(Ordering::SeqCst), 1);
    }

    // The page beside it goes, and another comes.
    let (b, _, [to, _]) = begin();
    let mut asked = vec![];
    let found = b.cache.find(1, &key(2, B), 0, b.cache.now(), |pages| {
        let is_there = asked.len() < 2;
        asked.extend(pages.iter().map(|page| page.key.va_page));
        all(pages);
        if asked.len() == 2 {
            b.cache.unmark(Some(&only(5)), A..=A);
            b.place(key(4, A + PAGE), &piece(0, 0)).unwrap();
        }
        if !is_there {
            let gone = pages.iter_mut().filter(|page| page.key.va_page == A);
            gone.for_each(|page| page.found = None);
        }
    });
    // Then without the page that is not its own.
    let news = [B, A, A + PAGE];
    assert_eq!(asked, [&[B, A], &news[..], &[B, A + PAGE]].concat());
    let tally = b.cache.tally();
    assert_eq!((found, tally.split, tally.asleep), (Some(to), [0; 2], 1));
}

/// The first to come to a page brings it to a run. A `TLBI` for a whole space takes no lock that he has.
#[test]
fn who_brings_a_page_to_a_run_walks_again_if_a_tlbi_overtakes_him() {
    let (b, marks) = marking();
    let unit = image(&piece(0, 0));
    b.cache
        .place(key(2, B), b.cache.now(), None, &unit, &b.at)
        .unwrap();
    let mut walks = 0;
    let found = b.cache.find(1, &key(2, B), 0, b.cache.now(), |pages| {
        walks += 1;
        if walks == 1 {
            all(pages);
            b.cache.forget(None, only(5), EVERYWHERE);
        }
    });
    assert_eq!((found, walks), (None, 2));
    assert_eq!(marks[1][0].load(Ordering::SeqCst), 0);
}

#[test]
fn a_page_beside_that_one_asid_has_leaves_a_run_that_is_common() {
    let (b, _) = marking();
    let [one, other] = [key(1, A), key(2, B)];
    for key in [one, other] {
        let unit = image(&piece(0, 0));
        b.cache
            .place(key, b.cache.now(), None, &unit, &b.at)
            .unwrap();
    }
    let walk = |cpu, key, is_apart: bool| {
        let look = |pages: &mut [Asked]| {
            for page in pages {
                page.found = Some(Mapping {
                    global: !is_apart || page.key == one,
                    ..Mapping::PAGE
                });
            }
        };
        b.cache.find(cpu, key, 0, b.cache.now(), look).unwrap()
    };
    let run = |key| b.cache.inner.lock().number(key);
    walk(0, &one, false);
    walk(0, &other, false);
    assert_eq!(run(&one), run(&other));
    walk(1, &one, true);
    assert_ne!(run(&one), run(&other));
}

#[test]
fn a_vcpu_gets_no_mark_of_a_run_that_goes_while_it_walks() {
    let (b, marks) = marking();
    b.place(key(2, B), &piece(0, 0)).unwrap();
    let found = b.cache.find(1, &key(2, B), 0, b.cache.now(), |pages| {
        all(pages);
        b.cache.drop_frame(2);
    });
    assert_eq!(found, None);
    assert_eq!(marks[1][0].load(Ordering::SeqCst), 0);
    // The number is given again.
    (0..2).for_each(|cpu| b.cache.quiet(cpu));
    b.place(key(3, A), &piece(0, 0)).unwrap();
    assert_eq!(marks[0][0].load(Ordering::SeqCst), 1);
    let gone = b.cache.find(1, &key(3, A), 0, b.cache.now(), |_| {});
    assert_eq!(gone, None);
}

/// The vCPU that names a page looks where it leads now, as it would to get the mark.
#[test]
fn who_names_a_page_that_stays_keeps_its_mark() {
    let global = Mapping {
        global: true,
        ..Mapping::PAGE
    };
    let larger = Mapping {
        bits: Mapping::PAGE.bits + 1,
        ..Mapping::PAGE
    };
    // What its tables lead to, whether it is the one of the two vCPUs that sends it, and who has the mark then.
    for (found, cpu, left) in [
        (Some(Mapping::PAGE), 0, [true, false]),
        (Some(Mapping::PAGE), 1, [false, true]),
        // It never had the mark.
        (Some(Mapping::PAGE), 2, [false, false]),
        (None, 0, [false, false]),
        // The run has noted the mapping as it was: another ASID's `TLBI`, or one for another address of it, would pass the page by.
        (Some(global), 0, [false, false]),
        (Some(larger), 0, [false, false]),
    ] {
        let (b, marks) = marking();
        let has = |cpu: usize| marks[cpu][0].load(Ordering::SeqCst) != 0;
        for key in [key(1, A), key(2, B)] {
            b.place(key, &piece(0, 0)).unwrap();
        }
        let its = b.cache.find(1, &key(2, B), 0, b.cache.now(), all);
        assert!(its.is_some() && has(0) && has(1));
        (0..3).for_each(|cpu| b.cache.quiet(cpu));
        let mut asked = vec![];
        let look = &mut |pages: &mut [Asked]| {
            for page in pages {
                asked.push(page.key);
                page.found = found;
            }
        };
        let sender = Some(Sender { cpu, look });
        let moment = b.cache.unmark_by(sender, Some(&only(5)), B..=B);
        assert_eq!([0, 1].map(has), left, "{found:?} of vCPU {cpu}");
        let looks = if cpu == 2 { vec![] } else { vec![key(2, B)] };
        assert_eq!(asked, looks);
        // The others are waited for as ever.
        assert!(!b.let_go(moment));
        let looked = [0, 1].map(|kept| u64::from(cpu != 2 && left.contains(&true) == (kept == 1)));
        assert_eq!(b.cache.tally().looked, looked);
    }
}

#[test]
fn nobody_waits_for_who_alone_had_the_mark_and_keeps_it() {
    let (b, marks) = marking();
    b.place(key(2, B), &piece(0, 0)).unwrap();
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    let look = &mut |pages: &mut [Asked]| all(pages);
    let sender = Some(Sender { cpu: 0, look });
    let moment = b.cache.unmark_by(sender, Some(&only(5)), B..=B);
    assert!(b.let_go(moment));
    // Whoever comes later has to walk, and the next change takes it from both.
    let its = b.cache.find(1, &key(2, B), 0, b.cache.now(), |_| {});
    assert_eq!(its, None);
    let its = b.cache.find(1, &key(2, B), 0, b.cache.now(), all);
    assert!(its.is_some());
    let moment = b.cache.unmark(Some(&only(5)), B..=B);
    assert!(!b.let_go(moment));
    assert!((0..2).all(|cpu| marks[cpu][0].load(Ordering::SeqCst) == 0));
}

#[test]
fn a_tlbi_during_the_look_of_another_takes_the_mark() {
    let (b, marks) = marking();
    b.place(key(2, B), &piece(0, 0)).unwrap();
    let look = &mut |pages: &mut [Asked]| {
        all(pages);
        b.cache.unmark(Some(&only(5)), B..=B);
    };
    let sender = Some(Sender { cpu: 0, look });
    let moment = b.cache.unmark_by(sender, Some(&only(5)), B..=B);
    assert_eq!(marks[0][0].load(Ordering::SeqCst), 0);
    assert!(!b.let_go(moment));
}

/// A vCPU has the mark of a page's run, by a mapping of the page alone. Now there is a block, and it names the page and finds it by that. Before
/// it looks at what is known of the page, the block goes, with a `TLBI` for another address of it: that names no page, as nobody has noted any by
/// the block. Then somebody does who walked there before.
#[test]
fn who_sends_a_tlbi_keeps_no_mark_by_a_block_that_goes_as_another_notes_it() {
    let (b, _) = marking();
    let page = key(2, B);
    b.place(page, &piece(0, 0)).unwrap();
    let run = b.cache.inner.lock().number(&page);
    assert!(b.cache.may(0)(run));
    let by_block = |pages: &mut [Asked]| {
        for page in pages {
            page.found = Some(Mapping {
                bits: 21,
                ..Mapping::PAGE
            });
        }
    };
    let mut walks = 0;
    let look = &mut |pages: &mut [Asked]| {
        by_block(pages);
        // Its first walk only says that there are larger mappings.
        let found = b.cache.find(1, &page, 0, b.cache.now(), |pages| {
            walks += 1;
            if walks <= 2 {
                by_block(pages);
            }
            if walks == 2 {
                b.cache.unmark(Some(&only(5)), B + PAGE..=B + PAGE);
            }
        });
        assert_eq!(found, None);
    };
    let sender = Some(Sender { cpu: 0, look });
    b.cache.unmark_by(sender, Some(&only(5)), B..=B);
    assert!(walks > 2, "it has noted the block, and looked again");
    let wide = b.cache.inner.lock().wide(&page);
    assert_eq!(wide, Some(21));
    assert!(!b.cache.may(0)(run), "nothing leads there any more");
}

/// Without marks, a page that sleeps goes to another address of its frame as somebody comes there. Whoever comes to it by the old address may have
/// read its number before.
#[cfg(feature = "orders")]
#[test]
fn who_comes_to_a_page_as_it_moves_to_another_address_finds_no_code_of_that() {
    use crate::orders::between::{act_after, has_acted};

    for steps in 0.. {
        let b: &'static Bench = Box::leak(Box::new(bench()));
        let [from, to] = [key(2, B), key(2, A)];
        b.place(from, &piece(0, 0)).unwrap();
        b.cache.forget(None, only(5), B..=B);
        (0..3).for_each(|cpu| b.cache.quiet(cpu));
        let act = move || {
            let is_free = b.cache.inner.try_lock().is_some();
            if is_free {
                let has_moved = b.cache.find(1, &to, 0, b.cache.now(), all).is_some();
                // Behind that the first may have woken it where it is, and then it doesn't move.
                assert!(has_moved || steps > 4, "{steps} steps");
            }
            is_free
        };
        act_after(steps, Box::new(act));
        let found = b.find(&from, 0);
        let whose = found.and_then(|found| b.origin(found.host));
        if let Some(its) = &whose {
            assert_eq!(its.key, from, "after {steps} steps");
        }
        if !has_acted() {
            assert!(steps > 4, "{steps} steps");
            break;
        }
    }
}

#[test]
fn all_pages_that_a_tlbi_names_have_to_stay() {
    let (b, marks) = marking();
    for key in [key(1, A), key(2, B)] {
        b.place(key, &piece(0, 0)).unwrap();
    }
    let look = &mut |pages: &mut [Asked]| {
        for page in pages {
            page.found = (page.key.frame == 1).then_some(Mapping::PAGE);
        }
    };
    let sender = Some(Sender { cpu: 0, look });
    b.cache
        .unmark_by(sender, Some(&only(5)), A.min(B)..=A.max(B));
    assert_eq!(marks[0][0].load(Ordering::SeqCst), 0);
}

#[test]
fn a_tlbi_waits_for_who_had_to_forget_a_mark_before_it_and_may_be_there_still() {
    let (b, _) = marking();
    b.cache.quiet(2);
    b.place(key(2, B), &piece(0, 0)).unwrap();
    assert!(b.cache.find(1, &key(2, B), 0, b.cache.now(), all).is_some());
    (0..2).for_each(|cpu| _ = b.cache.forget(Some(cpu), only(5), EVERYWHERE));
    b.cache.quiet(0);
    b.cache.quiet(2);
    b.cache.unmark(Some(&only(5)), B..=B);
    let moment = b.cache.unmark(Some(&only(5)), B..=B);
    (0..3).for_each(|cpu| b.cache.go_in(cpu));
    assert_eq!(
        b.cache.who_is_behind(moment).0,
        1 << 1,
        "vCPU 1 may be there"
    );
    assert_eq!(b.cache.tally().unmarked, 0);
    b.cache.quiet(1);
    assert!(b.cache.let_go(moment));
}

/// All are in code since before, and have been quiet at no moment that comes here. The second `TLBI` finds no mark, and one that is
/// still on its way out.
#[test]
fn a_tlbi_waits_for_who_lost_a_mark_to_it_or_to_another_before_and_for_nobody_else() {
    type Act = fn(&Cache) -> Moment;
    let acts: [Act; 4] = [
        |cache| cache.unmark(Some(&only(5)), B..=B),
        |cache| cache.unmark(Some(&only(5)), EVERYWHERE),
        |cache| cache.forget(None, only(5), EVERYWHERE),
        |cache| cache.forget(None, SpaceId(0)..=SpaceId(u32::MAX), EVERYWHERE),
    ];
    for (first, second) in acts
        .iter()
        .flat_map(|first| acts.map(|second| (first, second)))
    {
        let (b, _) = marking();
        b.cache.quiet(2);
        b.cache.go_to(2, SpaceId(6));
        b.place(key(2, B), &piece(0, 0)).unwrap();
        (0..3).for_each(|cpu| b.cache.go_in(cpu));
        assert!(b.cache.find(1, &key(2, B), 0, b.cache.now(), all).is_some());
        let moment = first(&b.cache);
        assert_eq!(b.cache.who_is_behind(moment).0, 0b11, "it took their marks");
        b.cache.quiet(0);
        let moment = second(&b.cache);
        let (who, last) = b.cache.who_is_behind(moment);
        assert_eq!(who, 1 << 1, "it may still be there");
        // Whoever comes to go in now is kept out as well.
        assert!(b.cache.missed(1).is_some());
        assert_eq!([0, 2].map(|cpu| b.cache.missed(cpu)), [None; 2]);
        b.cache.quiet(1);
        assert!(!b.cache.is_behind(1, last));
        assert!(b.cache.let_go(moment));
        assert_eq!(b.cache.missed(1), None);
    }
}

#[test]
fn a_tlbi_for_a_page_that_left_its_run_waits_for_who_may_be_there_since_before() {
    type Act = fn(&Cache) -> Moment;
    let acts: [Act; 2] = [
        |cache| cache.forget(None, only(5), EVERYWHERE),
        |cache| cache.unmark(Some(&only(5)), B..=B),
    ];
    // Somebody has the run's mark, or nobody. Then the page that left, and one that stayed.
    let cases = [(true, A), (true, B), (false, A), (false, B)];
    for (act, (is_held, page)) in acts.iter().flat_map(|act| cases.map(|case| (act, case))) {
        let (b, _) = marking();
        b.cache.go_to(2, SpaceId(6));
        for key in [key(1, A), key(2, B)] {
            b.place(key, &piece(0, 0)).unwrap();
        }
        let its = b.cache.find(1, &key(2, B), 0, b.cache.now(), all);
        assert!(its.is_some());
        act(&b.cache);
        if is_held {
            let its = b.cache.find(0, &key(2, B), 0, b.cache.now(), all);
            assert!(its.is_some());
        }
        let others = || [0, 2].map(|cpu| b.cache.quiet(cpu));
        others();
        let one_of_them = |pages: &mut [Asked]| {
            for page in pages {
                page.found = (page.key.frame == 2).then_some(Mapping::PAGE);
            }
        };
        let its = b.cache.find(2, &key(2, B), 0, b.cache.now(), one_of_them);
        assert!(its.is_some());
        assert_eq!(b.cache.tally().split, [1; 2]);
        let moment = b.cache.unmark(Some(&only(5)), page..=page);
        others();
        (0..3).for_each(|cpu| b.cache.go_in(cpu));
        assert_eq!(
            b.cache.who_is_behind(moment).0,
            1 << 1,
            "vCPU 1 may be there"
        );
        b.cache.quiet(1);
        assert!(b.cache.let_go(moment));
    }
}

#[test]
fn a_tlbi_for_an_asid_is_for_all_its_spaces_and_for_what_is_global() {
    let own = SpaceId::own;
    let spaces = [own(5, 0), own(5, 1), own(4, 0), own(6, 0)];
    let (one, global) = (key(1, A), key(2, FAR));
    type Act = fn(&Cache) -> Moment;
    // Which spaces still have the first page, and which the global one.
    let cases: [(Act, [bool; 4], [bool; 4]); 6] = [
        (
            |c| c.unmark(Some(&SpaceId::all_of(5)), A..=A),
            [false, false, true, true],
            [true; 4],
        ),
        (
            |c| c.unmark(Some(&SpaceId::all_of(5)), FAR..=FAR),
            [true; 4],
            [false; 4],
        ),
        (|c| c.unmark(None, A..=A), [false; 4], [true; 4]),
        (
            |c| c.forget(None, SpaceId::all_of(5), EVERYWHERE),
            [false, false, true, true],
            [false, false, true, true],
        ),
        (
            |c| c.forget(Some(0), SpaceId::own(5, 1)..=SpaceId::own(5, 1), A..=A),
            [true, false, true, true],
            [true; 4],
        ),
        (
            |c| c.forget(Some(1), SpaceId(0)..=SpaceId::GLOBAL, EVERYWHERE),
            [true; 4],
            [true; 4],
        ),
    ];
    for (case, (act, left, left_global)) in cases.into_iter().enumerate() {
        let (b, marks) = marking();
        let to = [one, global].map(|key| b.place(key, &piece(0, 0)).unwrap());
        for space in spaces {
            b.cache.go_to(0, space);
            for (key, to) in [one, global].into_iter().zip(to) {
                let look = |pages: &mut [Asked]| {
                    for page in pages {
                        page.found = Some(Mapping {
                            global: page.key == global,
                            ..Mapping::PAGE
                        });
                    }
                };
                let found = b.cache.find(0, &key, 0, b.cache.now(), look);
                assert_eq!(found, Some(to));
            }
        }
        act(&b.cache);
        let has = |space, run: usize| {
            b.cache.go_to(0, space);
            marks[0][run].load(Ordering::SeqCst) != 0
        };
        assert_eq!(spaces.map(|space| has(space, 0)), left, "case {case}");
        assert_eq!(
            spaces.map(|space| has(space, 1)),
            left_global,
            "case {case}"
        );
        assert!(!has(SpaceId(77), 0), "nobody was there");
    }
}

#[test]
fn a_tlbi_is_for_the_same_programs_where_many_others_have_code_at_these_addresses() {
    let own = |asid| SpaceId::own(asid, 0);
    let spaces = [own(5), SpaceId::own(5, 1), own(4), own(6)];
    let crowd = 1_u64 << 25;
    // Global for all; one that is global for the last program alone; one that is each program's; and the kernel's.
    let global = key(2, FAR);
    let (mixed, single) = (key(3, 3 << 25), key(1, A));
    let kernels = Key {
        ctx: Ctx::EL1,
        ..key(4, B)
    };
    let four = [single, mixed, global, kernels];
    let (none, all_four) = ([false; 4], [true; 4]);
    type Left = [[bool; 4]; 4];
    let named = SpaceId::all_of;
    let cases: [(Option<u16>, RangeInclusive<u64>, Left); 6] = [
        (
            Some(5),
            0..=A,
            [[false, false, true, true], all_four, all_four, all_four],
        ),
        (
            Some(5),
            0..=B + crowd * 2,
            [[false, false, true, true], all_four, all_four, none],
        ),
        (
            Some(77),
            crowd..=mixed.va_page,
            [all_four, none, all_four, all_four],
        ),
        (Some(77), crowd..=FAR, [all_four, none, none, all_four]),
        (None, 0..=crowd * 2, [none, all_four, all_four, none]),
        (None, EVERYWHERE, [none; 4]),
    ];
    for (case, (asid, va, left)) in cases.into_iter().enumerate() {
        let (b, marks) = marking_in(bench_of(1 << 16));
        for n in 0..80 {
            b.cache.go_to(0, own(9));
            let others = key(100 + n, crowd + n * PAGE);
            b.place(others, &piece(0, 0)).unwrap();
        }
        for key in four {
            b.place(key, &piece(0, 0)).unwrap();
        }
        for space in spaces {
            b.cache.go_to(0, space);
            for key in four {
                let look = |pages: &mut [Asked]| {
                    for page in pages {
                        let is_global = page.key == global
                            || page.key == kernels
                            || page.key == mixed && space == own(6);
                        page.found = Some(Mapping {
                            global: is_global,
                            ..Mapping::PAGE
                        });
                    }
                };
                assert!(b.cache.find(0, &key, 0, b.cache.now(), look).is_some());
            }
        }
        let runs = four.map(|key| b.cache.inner.lock().number(&key).unwrap() as usize);
        assert_eq!(BTreeSet::from(runs).len(), 4, "a run for each");
        (0..3).for_each(|cpu| b.cache.quiet(cpu));
        // The vCPU is in the last program.
        let waits = left.iter().any(|left| !left[3]);
        let moment = b.cache.unmark(asid.map(named).as_ref(), va);
        assert_eq!(b.let_go(moment), !waits, "case {case}");
        for (key, (run, left)) in four.iter().zip(runs.into_iter().zip(left)) {
            let has = spaces.map(|space| {
                b.cache.go_to(0, space);
                marks[0][run].load(Ordering::SeqCst) != 0
            });
            assert_eq!(has, left, "case {case}: {key:?}");
        }
    }
}

#[test]
fn what_a_vcpu_has_found_by_global_mappings_it_has_for_all_programs() {
    let (b, marks) = marking();
    let own = |asid| SpaceId::own(asid, 0);
    let (one, other) = (key(1, A), key(2, B));
    // Nobody has found them yet.
    for key in [one, other] {
        let unit = image(&piece(0, 0));
        b.cache
            .place(key, b.cache.now(), None, &unit, &b.at)
            .unwrap();
    }
    // The walks that a vCPU does to find a page in a space where the pages in `apart` are one ASID's.
    let walks = |cpu, space, at: usize, apart: &[Key]| {
        b.cache.go_to(cpu, own(space));
        let mut walks = Vec::new();
        let look = |pages: &mut [Asked]| {
            for page in pages {
                walks.push(page.key);
                page.found = Some(Mapping {
                    global: !apart.contains(&page.key),
                    ..Mapping::PAGE
                });
            }
        };
        let key = [one, other][at];
        assert!(b.cache.find(cpu, &key, 0, b.cache.now(), look).is_some());
        walks
    };
    assert_eq!(walks(0, 1, 0, &[]), [one]);
    assert_eq!(walks(0, 1, 1, &[]), [other]);
    // Another program has both, and another vCPU nothing.
    assert_eq!(walks(0, 2, 0, &[]), []);
    assert_eq!(walks(0, 2, 1, &[]), []);
    assert_eq!(walks(1, 2, 0, &[]), [one, other]);
    // An ASID's end is not theirs, but a page's is that of the whole run.
    b.cache.forget(None, SpaceId::all_of(2), EVERYWHERE);
    assert_eq!(walks(0, 2, 0, &[]), []);
    b.cache.unmark(Some(&SpaceId::all_of(3)), B..=B);
    assert_eq!(walks(0, 1, 0, &[]), [one, other]);
    b.cache.forget(Some(0), SpaceId(0)..=SpaceId::GLOBAL, B..=B);
    assert_eq!(walks(1, 1, 0, &[]), [one, other]);
    assert_eq!(walks(0, 1, 0, &[]), [one, other]);
    // Where a page is one ASID's it leaves, and each program finds it by itself from then on.
    b.cache.forget(Some(0), SpaceId(0)..=SpaceId::GLOBAL, B..=B);
    assert_eq!(walks(0, 1, 1, &[other]), [other; 2]);
    assert_eq!(walks(0, 1, 1, &[other]), []);
    // That it is global here is new, and noted before it counts.
    assert_eq!(walks(0, 2, 1, &[]), [other; 2]);
    assert_eq!(walks(1, 2, 1, &[]), [other]);
    assert_eq!(walks(1, 2, 0, &[]), []);
    let has = |cpu: usize| {
        marks[cpu]
            .iter()
            .filter(|mark| mark.load(Ordering::SeqCst) != 0)
    };
    // vCPU 0 has not been back in the first page's run.
    assert_eq!([has(0).count(), has(1).count()], [1, 2]);
}

/// Two programs have other libraries at the same addresses, and a kernel that goes from one to the other has the vCPU forget them.
/// The tables of a program: a page's frame and entry, by its address. It counts the looks at pages, and those at whole tables.
#[derive(Default)]
struct Own {
    pages: BTreeMap<u64, (u64, u64)>,
    table: u64,
    means: u64,
    /// Whether the pages are this program's alone.
    alone: bool,
    /// Pages that no table of the last level has, but larger mappings of so many bits.
    larger: BTreeMap<u64, u32>,
    looks: usize,
    same: usize,
}

impl Walks for Own {
    fn look(&mut self, pages: &mut [Asked]) {
        self.looks += pages.len();
        for page in pages {
            let va = page.key.va_page;
            let there = self.pages.get(&va).filter(|its| its.0 == page.key.frame);
            let larger = self.larger.get(&va);
            page.found = there.map(|_| Mapping {
                global: !self.alone,
                bits: larger.map_or(Mapping::PAGE.bits, |bits| *bits),
            });
            page.entry = there.filter(|_| larger.is_none()).map(|&(_, says)| Said {
                table: self.table,
                means: self.means,
                at: ((va % (1 << 25)) >> 12) as u16,
                says,
            });
        }
    }

    fn compare(&mut self, looks: &mut [Look]) {
        self.same += looks.len();
        for Look { says, is_same } in looks {
            let is_same_in = |its: &Arc<OfTable>| {
                let first = its.va >> 25 << 25;
                let entry = |at: u16| self.pages.get(&(first + (u64::from(at) << 12)));
                let is_its = |&(at, says): &(u16, u64)| entry(at).is_some_and(|its| its.1 == says);
                its.entries().iter().all(is_its)
            };
            let mut tables = says.tables.iter();
            let is_it = says.means.is_none_or(|means| means == self.means)
                && tables.clone().all(|its| its.table == self.table);
            let is_block_same = |&(key, by): &(Key, Mapping)| {
                self.larger.get(&key.va_page) == Some(&by.bits)
                    && by.global != self.alone
                    && self
                        .pages
                        .get(&key.va_page)
                        .is_some_and(|its| its.0 == key.frame)
            };
            *is_same =
                is_it.then(|| tables.all(is_same_in) && says.blocks.iter().all(is_block_same));
        }
    }
}

/// A kernel takes the entries of some pages away again and again, and each program has them back only once it comes there. So there are always some
/// that one of two programs lacks. Each such group once left for a run of its own, and here there were 24.
#[test]
fn pages_that_the_same_programs_lack_come_to_one_run() {
    const PAGES: u64 = 24;
    for (visits, few) in [(4, 1), (4, 2), (8, 2), (16, 1), (16, 4)] {
        let (b, _) = marking_in(bench_of(1 << 16));
        let keys: Vec<Key> = (0..PAGES).map(|n| key(n + 1, A + n * PAGE)).collect();
        for key in &keys {
            let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
            b.cache.place(*key, now, None, image, &b.at).unwrap();
        }
        let mut owns = [1, 2].map(|table| Own {
            table,
            ..Own::default()
        });
        let comes = |own: &mut Own, page: u64| {
            let (key, cpu) = (&keys[(page % PAGES) as usize], own.table as usize);
            own.pages.insert(key.va_page, (key.frame, key.frame));
            assert!(b.cache.find_by(cpu, key, 0, b.cache.now(), own).is_some());
        };
        for page in 0..PAGES {
            owns.iter_mut().for_each(|own| comes(own, page));
        }
        let mut runs = BTreeSet::new();
        for round in 0..300 {
            for page in [round * 5, round * 5 + 11] {
                let va = keys[(page % PAGES) as usize].va_page;
                owns.iter_mut().for_each(|own| _ = own.pages.remove(&va));
                let _: Moment = b.cache.unmark(None, va..=va);
            }
            for n in 0..visits {
                comes(&mut owns[usize::from(n < few)], round * 7 + n * 5);
            }
            let inner = b.cache.inner.lock();
            let numbers = keys.iter().filter_map(|key| inner.number(key));
            runs.insert(numbers.collect::<BTreeSet<_>>().len());
        }
        // Those that both have, those that the one lacks, and those that the other does.
        assert!(runs.last() <= Some(&3), "{visits}, {few}: {runs:?}");
    }
}

/// One of two programs lacks two pages, which are in a run together. When it has one of them back, that leaves for the run of those that both have, awake.
#[test]
fn a_page_that_comes_back_to_the_run_of_others_is_led_to_straight_once_all_were_quiet() {
    let (b, _) = marking_in(bench_of(1 << 16));
    let keys: Vec<Key> = (0..4).map(|n| key(n + 1, A + n * PAGE)).collect();
    let goes_on = piece(0, PAGE.cast_signed());
    let units: Vec<Found> = keys
        .iter()
        .map(|key| b.place(*key, &goes_on).unwrap())
        .collect();
    let mut owns = [1, 2].map(|table| Own {
        table,
        pages: keys
            .iter()
            .map(|key| (key.va_page, (key.frame, key.frame)))
            .collect(),
        alone: true,
        ..Own::default()
    });
    let come = |owns: &mut [Own; 2]| {
        for own in owns {
            for key in keys.iter().rev() {
                let found = b
                    .cache
                    .find_by(own.table as usize, key, 0, b.cache.now(), own);
                assert_eq!(found.is_some(), own.pages.contains_key(&key.va_page));
            }
        }
    };
    come(&mut owns);
    for lost in [1, 2] {
        let va = keys[lost].va_page;
        owns[1].pages.remove(&va);
        let _: Moment = b.cache.unmark(None, va..=va);
        // It goes to sleep, and then to its run.
        (0..2).for_each(|_| come(&mut owns));
    }
    let number = |at: usize| b.cache.inner.lock().number(&keys[at]);
    assert!(number(1) == number(2) && number(1) != number(0));
    let now = b.cache.now();
    let to = b.cache.find_by(1, &keys[1], 0, now, &mut owns[0]).unwrap();
    assert!(b.cache.link(b.asked(units[0]), to));
    let is_straight = || jump(units[0].host + 3) == to.host;
    owns[1].pages.insert(keys[1].va_page, (2, 2));
    come(&mut owns);
    assert!(number(1) == number(0) && number(1) != number(2));
    assert!(
        !is_straight(),
        "somebody may have found the first one alone"
    );
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    while b.cache.reclaim(&mut b.cache.inner.lock()) {}
    assert!(is_straight());
}

/// Somebody may write the tables above while a vCPU asks, so that each walk is by another table of the last level.
#[test]
fn a_page_that_is_found_by_another_table_each_time_comes_to_a_run_all_the_same() {
    /// Finds one page, and none of the others.
    struct Turns(Key, u64);
    impl Walks for Turns {
        fn look(&mut self, pages: &mut [Asked]) {
            self.1 += 1;
            for page in pages.iter_mut().filter(|page| page.key == self.0) {
                page.found = Some(Mapping {
                    global: true,
                    ..Mapping::PAGE
                });
                page.entry = Some(Said {
                    table: 10 + self.1 % 7,
                    means: 0,
                    at: ((page.key.va_page % (1 << 25)) >> 12) as u16,
                    says: page.key.frame,
                });
            }
        }

        fn compare(&mut self, looks: &mut [Look]) {
            looks.iter_mut().for_each(|look| look.is_same = None);
        }
    }

    const PAGES: u64 = 40;
    let (b, _) = marking_in(bench_of(1 << 16));
    let keys: Vec<Key> = (0..PAGES).map(|n| key(n + 1, A + n * PAGE)).collect();
    for key in &keys {
        let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
        b.cache.place(*key, now, None, image, &b.at).unwrap();
    }
    let mut own = Own {
        pages: keys
            .iter()
            .map(|key| (key.va_page, (key.frame, key.frame)))
            .collect(),
        ..Own::default()
    };
    for round in 0..500 {
        let at = |n: u64| &keys[(n % PAGES) as usize];
        for n in 0..4 {
            let key = at(round * 3 + n * 7);
            assert!((b.cache.find_by(1, key, 0, b.cache.now(), &mut own)).is_some());
        }
        let mut turns = Turns(*at(round * 11), round);
        assert!(
            (b.cache
                .find_by(2, &turns.0.clone(), 0, b.cache.now(), &mut turns))
            .is_some()
        );
        if round % 5 == 0 {
            let _: Moment = b.cache.unmark(None, A..=A + PAGES * PAGE - 1);
        }
    }
}

/// The kernel's pages are one run, however many tables they are in.
#[test]
fn a_vcpu_has_the_kernels_code_again_by_its_tables_entries() {
    let (b, marks) = marking_in(bench_of(1 << 16));
    let at = |n: u64| !0 << 40 | (n / 3) << 25 | (n % 3 * PAGE);
    let keys = [0, 3, 6, 1, 4, 7, 2, 5].map(|n| Key {
        ctx: EL1,
        ..key(1 + n, at(n))
    });
    let place = |key| {
        let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
        b.cache.place(key, now, None, image, &b.at).unwrap();
    };
    let mut own = Own {
        pages: keys.map(|key| (key.va_page, (key.frame, key.frame))).into(),
        ..Own::default()
    };
    let has = || {
        let its = marks[1].iter();
        its.filter(|mark| mark.load(Ordering::SeqCst) != 0).count()
    };
    let find = |own: &mut Own, key: &Key| {
        (own.looks, own.same) = (0, 0);
        let there = b.cache.find_by(1, key, 0, b.cache.now(), own).is_some();
        (there, has(), own.looks, own.same)
    };
    let forget = || {
        let _: Moment = (b.cache).forget(Some(1), SpaceId(0)..=SpaceId::GLOBAL, EVERYWHERE);
        assert_eq!(has(), 0);
    };
    for key in &keys {
        place(*key);
        assert!(find(&mut own, key).0);
    }
    assert_eq!(has(), 1);
    for key in &keys {
        forget();
        assert_eq!(find(&mut own, key), (true, 1, 0, 1));
    }
    // One more, which is in a table that has some.
    let last = Key {
        ctx: EL1,
        ..key(9, at(8))
    };
    own.pages.insert(last.va_page, (last.frame, last.frame));
    place(last);
    assert!(find(&mut own, &last).0);
    forget();
    assert_eq!(find(&mut own, &keys[0]), (true, 1, 0, 1));
    // An entry of the last table that leads elsewhere, and then one that is as good.
    let was = own.pages.insert(last.va_page, (100, 100)).unwrap();
    forget();
    assert!(!find(&mut own, &last).0);
    own.pages.insert(last.va_page, (was.0, was.1 + 1));
    forget();
    let (there, marked, looks, _) = find(&mut own, &keys[0]);
    assert!(there && looks >= 9, "{looks} looks");
    assert_eq!(marked, 1);
    forget();
    assert_eq!(find(&mut own, &last), (true, 1, 0, 1));
}

/// Some of a kernel's code is in blocks. One look at one page of each tells of the others, as a table's entries do of theirs.
#[test]
fn a_vcpu_has_the_kernels_code_again_by_a_page_of_each_larger_mapping() {
    // The last ones are for more than what one count is for, so each vCPU has to note them for itself.
    for bits in [21, 25, 30] {
        let (b, marks) = marking_in(bench_of(1 << 16));
        let kernels = |frame: u64, va| Key {
            ctx: EL1,
            ..key(frame, va)
        };
        // Four pages of one block, at the same places in the memory, one of the next block, and two of a table.
        let block = |n: u64| kernels((0x4000 + n) * PAGE, (!0 << 40) + n * PAGE);
        let behind = (1 << bits) / PAGE;
        let in_table = |n: u64| kernels(n, (!0 << 41) + n * PAGE);
        let blocks = [3, 0, 7, 1, behind].map(block);
        let keys = [blocks.as_slice(), &[1, 2].map(in_table)].concat();
        let mut own = Own {
            pages: keys
                .iter()
                .map(|key| (key.va_page, (key.frame, key.frame)))
                .collect(),
            larger: blocks.map(|key| (key.va_page, bits)).into(),
            ..Own::default()
        };
        let has = |cpu: usize| {
            let its = marks[cpu].iter();
            its.filter(|mark| mark.load(Ordering::SeqCst) != 0).count()
        };
        let find = |cpu, own: &mut Own, key: &Key| {
            (own.looks, own.same) = (0, 0);
            let there = b.cache.find_by(cpu, key, 0, b.cache.now(), own).is_some();
            (there, has(cpu), own.looks, own.same)
        };
        let all = SpaceId(0)..=SpaceId::GLOBAL;
        let forget = |cpu| {
            let _: Moment = b.cache.forget(Some(cpu), all.clone(), EVERYWHERE);
            assert_eq!(has(cpu), 0);
        };
        for key in &keys {
            let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
            b.cache.place(*key, now, None, image, &b.at).unwrap();
            assert!(find(1, &mut own, key).0);
        }
        for key in &keys {
            forget(1);
            assert_eq!(find(1, &mut own, key), (true, 1, 0, 1), "{bits} bits");
        }
        // Another vCPU, that never looked at a page. What it goes by is found by a TLBI for any address of the block.
        assert_eq!(find(2, &mut own, &keys[0]), (true, 1, 0, 1), "{bits} bits");
        let beside = block(5).va_page;
        let _: Moment = b.cache.forget(None, all.clone(), beside..=beside);
        assert_eq!([1, 2].map(has), [0; 2], "{bits} bits");
        assert_eq!(find(2, &mut own, &keys[0]), (true, 1, 0, 1), "{bits} bits");
        // The block leads elsewhere, or is a table now.
        for key in &blocks[..4] {
            own.pages.insert(key.va_page, (key.frame + 1, 0));
        }
        forget(1);
        assert!(!find(1, &mut own, &blocks[0]).0);
        for key in &blocks[..4] {
            own.pages.insert(key.va_page, (key.frame, 0));
            own.larger.remove(&key.va_page);
        }
        forget(1);
        let (there, _, looks, _) = find(1, &mut own, &blocks[0]);
        assert!(there && looks >= keys.len(), "{looks} looks");
        forget(1);
        assert_eq!(find(1, &mut own, &blocks[1]), (true, 1, 0, 1));
    }
}

#[test]
fn a_vcpu_has_all_that_a_tlbi_for_a_range_took_again_at_the_first_page() {
    // With room for all, or what nobody has a mark for falls asleep.
    let (b, marks) = marking_in(bench_of(1 << 16));
    let place = |key| {
        let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
        b.cache.place(key, now, None, image, &b.at).unwrap();
    };
    const RUNS: u64 = 5;
    const PAGES: u64 = 3;
    let at = |n: u64| A + (n << 25);
    let keys = |which: u64| {
        let pages = (0..RUNS).flat_map(move |n| (0..PAGES).map(move |page| (n, page)));
        pages.map(move |(n, page)| key(100 * which + PAGES * n + page, at(n) + page * PAGE))
    };
    // Two programs with other libraries at the same addresses.
    let mut programs = [1, 2].map(|which| Own {
        pages: keys(which)
            .map(|key| (key.va_page, (key.frame, key.frame)))
            .collect(),
        table: which,
        ..Own::default()
    });
    let find = |own: &mut Own, which: u64, key: Key| {
        b.cache.go_to(1, SpaceId::own(which as u16, 0));
        let there = b.cache.find_by(1, &key, 0, b.cache.now(), own);
        b.cache.give_back_taken(1, own);
        there.is_some()
    };
    let forget = || {
        let range = at(0)..=at(RUNS);
        let _: Moment = b.cache.forget(Some(1), SpaceId(0)..=SpaceId::GLOBAL, range);
    };
    let has = || {
        let its = marks[1].iter();
        its.filter(|mark| mark.load(Ordering::SeqCst) != 0).count() as u64
    };
    for (own, which) in programs.iter_mut().zip([1, 2]) {
        forget();
        for key in keys(which) {
            place(key);
            assert!(find(own, which, key));
        }
        assert_eq!(has(), RUNS, "of the program that runs alone");
    }
    // Back and forth. When the second program came, the first one's pages left for runs of their own, so those are asked for once
    // more. Then all pages are looked at in one go, and from then on one table for each run.
    let first = |which| keys(which).next().unwrap();
    for turn in 0..4 {
        for (own, which) in programs.iter_mut().zip([1, 2]) {
            forget();
            assert_eq!(has(), 0);
            (own.looks, own.same) = (0, 0);
            assert!(find(own, which, first(which)));
            if turn > 0 {
                assert_eq!(has(), RUNS, "turn {turn}, program {which}");
            }
            if turn > 1 {
                assert_eq!(own.looks, 0, "turn {turn}");
                assert!(own.same >= RUNS as usize - 1);
            }
            assert!(keys(which).all(|key| find(own, which, key)));
        }
    }
    let [own, _] = &mut programs;
    // Each run is asked for once more, or it would soon be one that [nobody uses](runs::CHANCES).
    forget();
    b.cache.go_to(1, SpaceId::own(1, 0));
    for key in keys(1) {
        assert!(b.cache.find_by(1, &key, 0, b.cache.now(), own).is_some());
    }
    // A page that isn't there any more keeps its run from coming back.
    let last = keys(1).next_back().unwrap();
    let was = own.pages.remove(&last.va_page).unwrap();
    forget();
    assert!(find(own, 1, first(1)));
    assert_eq!(has(), RUNS - 1);
    // Another entry may be as good, but that takes a look at the pages, by whoever asks for one. Then it is known.
    own.pages.insert(last.va_page, (was.0, was.1 + 1));
    forget();
    assert!(find(own, 1, first(1)));
    assert_eq!(has(), RUNS - 1);
    assert!(find(own, 1, last));
    forget();
    own.looks = 0;
    assert!(find(own, 1, first(1)));
    assert_eq!((has(), own.looks), (RUNS, 0));
    // A TLBI for all that it has found says nothing against what tables said.
    let _: Moment = (b.cache).forget(Some(1), SpaceId(0)..=SpaceId::GLOBAL, EVERYWHERE);
    own.looks = 0;
    assert!(find(own, 1, first(1)));
    assert_eq!(own.looks, 0);
    // But its registers may say something else of the same entries.
    own.means = 1;
    let _: Moment = (b.cache).forget(Some(1), SpaceId::COMMON..=SpaceId::COMMON, EVERYWHERE);
    own.looks = 0;
    assert!(find(own, 1, first(1)));
    assert_eq!(own.looks, PAGES as usize);
    assert!(keys(1).all(|key| find(own, 1, key)));
    // A page that comes to a run by another vCPU's tables is one that this one hasn't found.
    forget();
    let new = key(99, at(2) + PAGES * PAGE);
    place(new);
    let mut other = Own::default();
    other.pages.clone_from(&own.pages);
    other.pages.insert(new.va_page, (new.frame, 7));
    b.cache.go_to(0, SpaceId::own(3, 0));
    for key in keys(1).chain([new]) {
        let look = |pages: &mut [Asked]| other.look(pages);
        assert!(b.cache.find(0, &key, 0, b.cache.now(), look).is_some());
    }
    assert!(find(own, 1, first(1)));
    assert_eq!(has(), RUNS - 1);
    // The number of a run without pages is free for another, whatever the tables say of those that it had.
    forget();
    for key in keys(1).filter(|key| key.va_page >> 25 == at(1) >> 25) {
        let _: Moment = b.cache.drop_frames(key.frame..=key.frame);
    }
    assert!(find(own, 1, first(1)));
    assert_eq!(has(), RUNS - 2);
}

/// Of all the runs that a vCPU has ever found it uses few, and each look takes time for each that it gives back.
#[test]
fn a_run_that_nobody_comes_to_is_given_back_no_more_until_somebody_does() {
    const RUNS: u64 = 5;
    let (b, marks) = marking_in(bench_of(1 << 16));
    let keys: Vec<Key> = (0..RUNS).map(|n| key(n + 1, A + (n << 25))).collect();
    for key in &keys {
        let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
        b.cache.place(*key, now, None, image, &b.at).unwrap();
    }
    let mut own = Own {
        pages: keys
            .iter()
            .map(|key| (key.va_page, (key.frame, key.frame)))
            .collect(),
        ..Own::default()
    };
    let mut comes = |key: &Key| {
        own.looks = 0;
        assert!(
            b.cache
                .find_by(1, key, 0, b.cache.now(), &mut own)
                .is_some()
        );
        b.cache.give_back_taken(1, &mut own);
        own.looks
    };
    let forget = || {
        let _: Moment = (b.cache).forget(Some(1), SpaceId(0)..=SpaceId::GLOBAL, EVERYWHERE);
    };
    let has = || {
        let its = marks[1].iter();
        its.filter(|mark| mark.load(Ordering::SeqCst) != 0).count() as u64
    };
    keys.iter().for_each(|key| {
        comes(key);
    });
    for time in 0..runs::CHANCES {
        forget();
        comes(&keys[0]);
        assert_eq!(has(), RUNS, "time {time}");
    }
    forget();
    comes(&keys[0]);
    assert_eq!(has(), 1, "the one that it comes to each time");
    // What a table said of it is known still.
    assert_eq!(comes(&keys[4]), 0);
    assert_eq!(has(), 2);
    let looks = |comes: &mut dyn FnMut(&Key) -> usize, times: usize, many: u64| {
        for time in 0..times {
            forget();
            comes(&keys[0]);
            assert_eq!(has(), many, "time {time} of {times}");
        }
    };
    // It was asked for as soon as it was passed by, so it is used. The first one is asked for by whoever comes to it each time.
    looks(&mut comes, 2 * runs::CHANCES, 2);
    // Now nobody wants it for longer than it takes to be worth that.
    looks(&mut comes, runs::CHANCES + 1, 1);
    comes(&keys[4]);
    looks(&mut comes, runs::CHANCES, 2);
    looks(&mut comes, 1, 1);
    // Once more of them have passed it by than tell anything, none goes past it, and what a table said of it stays known.
    looks(&mut comes, runs::CHANCES, 1);
    let passed = || b.cache.tally().given_back[3];
    let before = passed();
    looks(&mut comes, 2, 1);
    assert_eq!(passed(), before);
    assert_eq!(comes(&keys[4]), 0);
    assert_eq!(has(), 2);
}

#[test]
fn what_an_entry_says_of_a_new_page_is_no_word_for_the_page_that_it_led_to_before() {
    let (b, _) = marking_in(bench_of(1 << 16));
    let [old, beside, new] = [key(1, A), key(2, A + PAGE), key(3, A)];
    for key in [old, beside, new] {
        let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
        b.cache.place(key, now, None, image, &b.at).unwrap();
    }
    let its = |key: &Key| (key.va_page, (key.frame, key.frame));
    let mut own = Own {
        pages: [old, beside].iter().map(its).collect(),
        ..Own::default()
    };
    let find = |own: &mut Own, cpu: usize, key: &Key| {
        let there = b.cache.find_by(cpu, key, 0, b.cache.now(), own);
        there.is_some()
    };
    let end = || (b.cache).unmark(Some(&SpaceId::all_of(9)), 0..=A + (1 << 25) - 1);
    for cpu in [1, 0] {
        b.cache.go_to(cpu, SpaceId::own(cpu as u16 + 1, 0));
    }
    // Both know the run by its table.
    for _ in 0..2 {
        end();
        for cpu in [1, 0] {
            assert!([old, beside].iter().all(|key| find(&mut own, cpu, key)));
        }
    }
    // The kernel writes the entry, and a vCPU finds the new page before the TLBI. It comes to the run of the old one.
    own.pages.extend([its(&new)]);
    assert!(find(&mut own, 1, &new));
    assert!(find(&mut own, 0, &beside));
    end();
    assert!(find(&mut own, 0, &beside));
    assert!(!find(&mut own, 0, &old));
}

#[test]
fn a_vcpu_has_the_runs_again_of_a_program_whose_libraries_lie_beside_the_last_ones() {
    let (b, marks) = marking_in(bench_of(1 << 16));
    let keys = [0, 1, 2, 3].map(|n| key(n + 1, A + (n << 25)));
    for key in keys {
        let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
        b.cache.place(key, now, None, image, &b.at).unwrap();
    }
    // The one has the first two, and the other the last two.
    let mut programs = [&keys[..2], &keys[2..]].map(|keys| {
        let its = |key: &Key| (key.va_page, (key.frame, key.frame));
        let own = Own {
            pages: keys.iter().map(its).collect(),
            table: keys[0].frame,
            ..Own::default()
        };
        (keys, own)
    });
    b.cache.go_to(1, SpaceId::own(1, 0));
    let has = || {
        let its = marks[1].iter();
        its.filter(|mark| mark.load(Ordering::SeqCst) != 0).count()
    };
    // For all of them at once, or for each program's.
    let all = A..=keys[3].va_page;
    let each = [A..=keys[1].va_page, keys[2].va_page..=keys[3].va_page];
    for ranges in [core::slice::from_ref(&all), &each] {
        for turn in 0..4 {
            for (keys, own) in &mut programs {
                for range in ranges {
                    let spaces = SpaceId(0)..=SpaceId::GLOBAL;
                    let _: Moment = b.cache.forget(Some(1), spaces, range.clone());
                }
                b.cache.give_back_taken(1, own);
                if turn > 1 {
                    assert_eq!(has(), 2, "turn {turn} by {} ranges", ranges.len());
                }
                let now = b.cache.now();
                assert!(
                    keys.iter()
                        .all(|key| b.cache.find_by(1, key, 0, now, own).is_some())
                );
            }
        }
    }
}

#[test]
fn what_the_end_of_a_program_takes_from_all_vcpus_they_have_again_at_the_first_page() {
    let (b, marks) = marking_in(bench_of(1 << 16));
    const RUNS: u64 = 10;
    let at = |n: u64| A + (n << 25);
    let keys: Vec<Key> = (0..2 * RUNS)
        .map(|n| key(n + 1, at(n / 2) + n % 2 * PAGE))
        .collect();
    for &key in &keys {
        let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
        b.cache.place(key, now, None, image, &b.at).unwrap();
    }
    let pages = keys.iter().map(|key| (key.va_page, (key.frame, key.frame)));
    let mut own = Own {
        pages: pages.collect(),
        ..Own::default()
    };
    let find = |own: &mut Own, cpu: usize, key: &Key| {
        let there = b.cache.find_by(cpu, key, 0, b.cache.now(), own);
        b.cache.give_back_taken(cpu, own);
        there.is_some()
    };
    let has = || {
        [0, 1].map(|cpu: usize| {
            let its = marks[cpu].iter();
            its.filter(|mark| mark.load(Ordering::SeqCst) != 0).count() as u64
        })
    };
    // One TLBI is for a large library, and each of the others for a MiB in a table.
    let ends = || {
        let small = (RUNS / 2..RUNS).map(|n| at(n)..=at(n) + (1 << 20) - 1);
        let ranges = std::iter::once(0..=at(RUNS / 2) - 1).chain(small);
        let end = |range| b.cache.unmark(Some(&SpaceId::all_of(9)), range);
        ranges.map(end).last().unwrap()
    };
    for cpu in [0, 1] {
        b.cache.go_to(cpu, SpaceId::own(cpu as u16 + 1, 0));
    }
    // What the tables say is noted when all of a run's pages are looked at.
    for _ in 0..2 {
        assert!((0..2).all(|cpu| keys.iter().all(|key| find(&mut own, cpu, key))));
        assert_eq!(has(), [RUNS; 2]);
        let moment = ends();
        assert_eq!(has(), [0; 2]);
        // Both may still be in code by the marks that they had.
        assert!(!b.let_go(moment));
        (0..2).for_each(|cpu| b.cache.quiet(cpu));
        assert!(b.let_go(moment));
    }
    for cpu in [0, 1] {
        (own.looks, own.same) = (0, 0);
        assert!(find(&mut own, cpu, &keys[0]));
        assert_eq!((own.looks, own.same), (0, RUNS as usize));
    }
    assert_eq!(has(), [RUNS; 2]);

    // The kernel changed an entry before that, for a page that nobody ran since.
    let last = keys.last().unwrap();
    own.pages.insert(last.va_page, (77, 77));
    ends();
    assert!(find(&mut own, 1, &keys[0]));
    assert_eq!(has(), [0, RUNS - 1]);
    assert!(!find(&mut own, 1, last));

    // Another program ends as a vCPU looks at what the last one took from it. What it saw is no word for what comes after that.
    ends();
    let mut late = Late {
        own: &mut own,
        then: Some(&ends),
    };
    assert!(
        b.cache
            .find_by(1, &keys[0], 0, b.cache.now(), &mut late)
            .is_some()
    );
    let before = has()[1];
    late.then = Some(&ends);
    b.cache.give_back_taken(1, &mut late);
    assert_eq!((before, has()), (1, [0; 2]));
    assert!(find(&mut own, 1, &keys[0]));
    assert_eq!(has(), [0, RUNS - 1]);
}

/// Tables that a vCPU looks at as a whole, and right behind the first look something happens.
struct Late<'a> {
    own: &'a mut Own,
    then: Option<&'a dyn Fn() -> Moment>,
}

impl Walks for Late<'_> {
    fn look(&mut self, pages: &mut [Asked]) {
        self.own.look(pages);
    }

    fn compare(&mut self, looks: &mut [Look]) {
        self.own.compare(looks);
        if let Some(then) = self.then.take() {
            then();
        }
    }
}

#[test]
fn a_vcpu_whose_registers_say_something_else_of_tables_has_no_run_again_by_what_they_said() {
    let (b, marks) = marking_in(bench_of(1 << 16));
    let keys = [0, 1, 2].map(|n| key(n + 1, A + (n << 25)));
    let mut own = Own {
        pages: keys
            .iter()
            .map(|key| (key.va_page, (key.frame, key.frame)))
            .collect(),
        alone: true,
        ..Own::default()
    };
    for key in keys {
        let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
        b.cache.place(key, now, None, image, &b.at).unwrap();
    }
    b.cache.go_to(1, SpaceId::own(1, 0));
    let find = |own: &mut Own, key: &Key| {
        let there = b.cache.find_by(1, key, 0, b.cache.now(), own);
        b.cache.give_back_taken(1, own);
        assert!(there.is_some());
        own.looks
    };
    let range = |_: &mut Own| {
        let range = A..=keys[2].va_page;
        let _: Moment = b.cache.forget(Some(1), SpaceId(0)..=SpaceId::GLOBAL, range);
    };
    let has = || {
        let its = marks[1].iter();
        its.filter(|mark| mark.load(Ordering::SeqCst) != 0).count()
    };
    // The program's own pages keep their marks at that, as they have an ASID.
    let write = |own: &mut Own| {
        own.means += 1;
        let common = SpaceId::COMMON..=SpaceId::COMMON;
        let _: Moment = b.cache.forget(Some(1), common, EVERYWHERE);
    };
    // Before a `TLBI` for a range takes the marks, or behind it.
    for writes_first in [true, false] {
        // What the tables say is noted when it asks for a page again.
        for _ in 0..2 {
            for key in &keys {
                find(&mut own, key);
            }
            range(&mut own);
        }
        let before = find(&mut own, &keys[0]);
        assert_eq!(has(), 3);
        if writes_first {
            write(&mut own);
            range(&mut own);
        } else {
            range(&mut own);
            write(&mut own);
        }
        assert_eq!(find(&mut own, &keys[0]), before + 1);
        assert_eq!(has(), 1);
    }
}

#[test]
fn a_vcpu_has_a_run_that_is_new_to_it_by_what_another_one_s_table_said() {
    const PAGES: u64 = 5;
    let (b, marks) = marking_in(bench_of(1 << 16));
    let keys = |n: u64| key(n + 1, A + n * PAGE);
    let place = |n| {
        let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
        b.cache.place(keys(n), now, None, image, &b.at).unwrap();
    };
    let mut own = Own::default();
    // How many pages it looks at.
    let find = |cpu: usize, own: &mut Own, n: u64| {
        let before = own.looks;
        let there = b.cache.find_by(cpu, &keys(n), 0, b.cache.now(), own);
        assert!(there.is_some());
        assert!(
            marks[cpu]
                .iter()
                .any(|mark| mark.load(Ordering::SeqCst) != 0)
        );
        own.looks - before
    };
    let forget = |cpu| {
        _ = b
            .cache
            .forget(Some(cpu), SpaceId(0)..=SpaceId::GLOBAL, EVERYWHERE)
    };
    for n in 0..PAGES {
        place(n);
        own.pages.insert(keys(n).va_page, (n + 1, n + 1));
        find(0, &mut own, n);
    }
    // The table that they came by says the same to the others.
    assert_eq!([1, 2].map(|cpu| find(cpu, &mut own, 1)), [0; 2]);
    // Even when nobody is left who knows of it.
    (0..3).for_each(forget);
    assert_eq!(find(2, &mut own, 0), 0);
    // It has a look at another table, or where the registers say something else.
    let mut others = [
        Own {
            table: 1,
            ..Own::default()
        },
        Own {
            means: 1,
            ..Own::default()
        },
    ];
    for other in &mut others {
        other.pages.clone_from(&own.pages);
        forget(1);
        assert_eq!(find(1, other, 0), PAGES as usize);
    }
    // Two tables are known.
    forget(1);
    assert_eq!(find(1, &mut others[0], 0), 0);
    // Who knows the rest looks at the page that is new, and has its table say so.
    let own = &mut others[1];
    forget(2);
    assert_eq!(find(2, own, 0), 0);
    place(PAGES);
    own.pages
        .insert(keys(PAGES).va_page, (PAGES + 1, PAGES + 1));
    assert_eq!(find(2, own, PAGES), 1);
    forget(0);
    assert_eq!(find(0, own, 0), 0);
    // An entry that says something else is one that all look at, and the page that it was for leaves.
    own.pages.insert(keys(3).va_page, (4, 99));
    b.cache.unmark(None, keys(3).va_page..=keys(3).va_page);
    assert_eq!(find(0, own, 0), 2);
    forget(1);
    assert_eq!(find(1, own, 0), 0);
}

#[test]
fn a_tlbi_for_addresses_without_code_takes_no_lock() {
    let (b, _) = marking();
    let data = |va: u64| b.cache.unmark(None, va..=va);
    let elsewhere = A + (1 << 40);
    let locked = b.cache.inner.lock();
    assert_eq!([A, elsewhere].map(data), [Moment::PAST; 2]);
    drop(locked);
    // Somebody may be in the page after it was dropped, so a `dsb` waits for that.
    b.place(key(1, A), &piece(0, 0)).unwrap();
    let dropped = b.cache.make_room(&key(0, A), 0, 0, &mut || false);
    assert_eq!(b.cache.tally().pages, 0);
    assert!(data(A) >= dropped);
    let locked = b.cache.inner.lock();
    assert_eq!(data(elsewhere), Moment::PAST);
    // Nor in the page beside it, which has never had any.
    assert_eq!(data(A + PAGE), Moment::PAST);
    drop(locked);
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    // The next that takes the lock clears it away.
    assert!(b.cache.let_go(data(A)));
    let _locked = b.cache.inner.lock();
    assert_eq!(data(A), Moment::PAST);
}

#[test]
fn a_tlbi_for_data_beside_code_takes_no_lock() {
    let (b, _) = marking();
    let one = key(1, A);
    b.place(one, &piece(0, 0)).unwrap();
    let data = |va: u64| b.cache.unmark(None, va..=va);
    let find = |bits| {
        let look = |pages: &mut [Asked]| {
            for page in pages {
                page.found = Some(Mapping {
                    bits,
                    ..Mapping::PAGE
                });
            }
        };
        assert!(b.cache.find(1, &one, 0, b.cache.now(), look).is_some());
    };
    find(PAGE.ilog2());
    for (va, locked) in [(A + (1 << 40), 0), (B, 0), (A, 1), (B, 1)] {
        data(va);
        assert_eq!(b.cache.tally().named, [locked, 0], "{va:#x}");
    }
    // Then B is one of the addresses by which it was found.
    find(21);
    data(B);
    assert_eq!(b.cache.tally().named, [2, 0]);
    // It is another table's.
    data(A + (1 << 25));
    assert_eq!(b.cache.tally().named, [2, 0]);
}

/// Tables that lead to every page by such a mapping.
fn by(mapping: Mapping) -> impl FnMut(&mut [Asked]) {
    move |pages| pages.iter_mut().for_each(|page| page.found = Some(mapping))
}

/// Firmware maps all memory by blocks of 1 GiB, and without an MMU there is one mapping of all addresses. Each `TLBI` may be for the code
/// found there, but only for as long as a vCPU goes by that.
#[test]
fn a_tlbi_takes_no_lock_for_a_large_mapping_that_nobody_goes_by_any_more() {
    let all = |b: &Bench, cpu| {
        b.cache
            .forget(cpu, SpaceId::own(0, 0)..=SpaceId::GLOBAL, EVERYWHERE)
    };
    let by_itself = |b: &Bench| all(b, Some(1));
    let by_another = |b: &Bench| all(b, None);
    // The block's, before it is split into pages.
    let by_address = |b: &Bench| b.cache.unmark(None, A..=A);
    let ways: [&dyn Fn(&Bench) -> Moment; 3] = [&by_itself, &by_another, &by_address];
    for (bits, forget) in [30, 48]
        .into_iter()
        .flat_map(|bits| ways.map(|way| (bits, way)))
    {
        let (b, _) = marking();
        let keys = [key(1, A), key(2, A + (1 << 26))];
        for key in keys {
            b.place(key, &piece(0, 0)).unwrap();
        }
        let find = |bits| {
            for key in &keys {
                let look = by(Mapping {
                    bits,
                    ..Mapping::PAGE
                });
                assert!(b.cache.find(1, key, 0, b.cache.now(), look).is_some());
            }
        };
        // At addresses that never had code.
        let takes_the_lock = || {
            let before = b.cache.tally().named[0];
            b.cache.unmark(None, A + (1 << 29)..=A + (1 << 29));
            b.cache.tally().named[0] - before
        };
        find(PAGE.ilog2());
        assert_eq!(takes_the_lock(), 0);
        b.cache
            .forget(None, SpaceId::own(0, 0)..=SpaceId::GLOBAL, EVERYWHERE);
        find(bits);
        assert_eq!([takes_the_lock(), takes_the_lock()], [1, 1], "{bits}");
        // It is still in the code.
        forget(&b);
        assert_eq!(takes_the_lock(), 1, "{bits}");
        find(PAGE.ilog2());
        takes_the_lock();
        (0..3).for_each(|cpu| b.cache.quiet(cpu));
        takes_the_lock();
        assert_eq!(takes_the_lock(), 0, "{bits}");
        find(bits);
        assert_eq!(takes_the_lock(), 1, "{bits}");
    }
}

#[test]
fn a_tlbi_beside_code_waits_for_who_may_still_be_in_what_was_there() {
    let (b, _) = marking();
    let (one, two) = (key(1, A), key(2, A + PAGE));
    for key in [one, two] {
        b.place(key, &piece(0, 0)).unwrap();
    }
    let data = || b.cache.unmark(None, two.va_page..=two.va_page);
    let dropped = b.cache.drop_frames(two.frame..=two.frame);
    assert!(data() >= dropped);
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    assert!(b.cache.let_go(data()));
}

#[test]
fn the_digest_of_a_page_with_units_takes_no_lock() {
    let b = bench();
    let digest = PageDigest(7);
    let since = b.cache.now();
    let unit = image(&piece(0, 0));
    let placed = b.cache.place(key(1, A), since, Some(digest), &unit, &b.at);
    assert!(placed.is_ok());
    let locked = b.cache.inner.lock();
    assert_eq!(b.cache.digest(&key(1, A)), Some(digest));
    drop(locked);
    // The same frame elsewhere has the same words.
    assert_eq!(b.cache.digest(&key(1, B)), Some(digest));
    b.change(1);
    assert_eq!(b.cache.digest(&key(1, A)), None);
}

#[test]
fn a_page_is_found_by_its_address_and_half_its_digest() {
    let b = bench();
    let since = b.cache.now();
    let unit = image(&piece(0, 0));
    for frame in [1, 2] {
        let digest = Some(PageDigest(3 << 32 | frame));
        let placed = b.cache.place(key(frame, A), since, digest, &unit, &b.at);
        assert!(placed.is_ok());
    }
    let at = |va: u64, digest: u32| b.cache.page_at(EL0, va, digest);
    assert_eq!([at(A, 1), at(A, 2)], [Some(key(1, A)), Some(key(2, A))]);
    assert_eq!([at(A, 3), at(B, 1), at(A + 4, 1)], [None; 3]);
    assert_eq!(b.cache.page_at(Ctx::EL1, A, 1), None);
    b.change(1);
    assert_eq!(at(A, 1), None);
}

#[test]
fn the_first_mapping_larger_than_a_page_or_a_part_is_walked_to_twice() {
    // How large, where the other vCPU's page is, and an address without code.
    for (bits, beside, data) in [
        (21, A + 4 * PAGE, A + (1 << 20)),
        (30, A + (1 << 26), A + (1 << 29)),
    ] {
        let (b, marks) = marking();
        let keys = [key(1, A), key(2, beside)];
        for key in keys {
            let unit = image(&piece(0, 0));
            b.cache
                .place(key, b.cache.now(), None, &unit, &b.at)
                .unwrap();
        }
        let wide = Mapping {
            bits,
            ..Mapping::PAGE
        };
        // A `TLBI` for the mapping comes in the middle of the first walk, and another vCPU finds a page by a mapping as wide
        // just behind it.
        let mut walks = 0;
        let found = b.cache.find(0, &keys[0], 0, b.cache.now(), |pages| {
            walks += 1;
            if walks == 1 {
                assert_eq!(b.cache.unmark(None, data..=data), Moment::PAST);
                let mut other = Looks(by(wide));
                b.cache
                    .counted(1, &mut other)
                    .look(&mut [Asked::new(keys[1])]);
            }
            // What was there before the `TLBI`, and nothing after it.
            pages
                .iter_mut()
                .for_each(|page| page.found = (walks == 1).then_some(wide));
        });
        assert_eq!((found, walks), (None, 2), "{bits} bits");
        assert_eq!(marks[0][0].load(Ordering::SeqCst), 0);
    }
}

#[test]
fn a_tlbi_is_for_the_pages_whose_mapping_has_the_address_and_for_no_others() {
    // By how large a mapping the page was found, how far from it the address is that is named, and whether it is for the page.
    let of_page = |bits| Mapping {
        bits,
        ..Mapping::PAGE
    };
    let cases = [
        (14, PAGE - 1, true),
        (14, PAGE, false),
        (12, PAGE, false),
        (21, (1 << 21) - 1, true),
        (21, 1 << 21, false),
        (25, 1 << 24, true),
        (30, 1 << 29, true),
        (30, 1 << 30, false),
    ];
    // A is where each of them begins.
    let a = 4 << 30;
    for (bits, offset, is_for_it) in cases {
        for one_vcpu in [false, true] {
            let (b, marks) = marking();
            // Another that was found by the largest of all, elsewhere.
            for (key, bits) in [(key(2, 1 << 40), 30), (key(1, a), bits)] {
                b.place(key, &piece(0, 0)).unwrap();
                let look = |pages: &mut [Asked]| {
                    for page in pages {
                        page.found = Some(of_page(bits));
                    }
                };
                assert!(b.cache.find(1, &key, 0, b.cache.now(), look).is_some());
            }
            let has = |run: usize| marks[1][run].load(Ordering::SeqCst) != 0;
            assert_eq!([0, 1].map(has), [true; 2]);
            let at = a + offset..=a + offset;
            if one_vcpu {
                b.cache.forget(Some(1), only(5), at);
                // It asks again for what one table of the last level leads to.
                let near = offset < 1 << 25;
                assert_eq!([0, 1].map(has), [true, !(is_for_it || near)], "{bits} bits");
            } else {
                b.cache.unmark(Some(&only(5)), at);
                assert_eq!([0, 1].map(has), [true, !is_for_it], "{bits} bits");
            }
        }
    }
}

#[test]
fn a_tlbi_for_a_block_waits_for_who_may_still_be_in_a_page_of_it_that_fell_asleep() {
    let (b, _) = marking();
    let one = key(1, 4 << 30);
    b.place(one, &piece(0, 0)).unwrap();
    let by_block = |pages: &mut [Asked]| {
        for page in pages {
            page.found = Some(Mapping {
                global: false,
                bits: 25,
            });
        }
    };
    assert!(b.cache.find(1, &one, 0, b.cache.now(), by_block).is_some());
    let slept = b.cache.drop_frame(1);
    let (within, behind) = (one.va_page + (1 << 24), one.va_page + (1 << 25));
    assert_eq!(b.cache.unmark(None, within..=within), slept);
    assert_eq!(b.cache.unmark(None, behind..=behind), Moment::PAST);
}

#[test]
fn pages_that_come_back_one_by_one_leave_the_others_where_they_are() {
    const PAGES: u64 = 40;
    let (b, marks) = marking_in(bench_of(1 << 16));
    let keys: Vec<Key> = (0..PAGES).map(|n| key(n + 1, A + n * PAGE)).collect();
    let mut own = Own {
        table: 1,
        ..Own::default()
    };
    for &key in &keys {
        let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
        b.cache.place(key, now, None, image, &b.at).unwrap();
        own.pages.insert(key.va_page, (key.frame, key.frame));
        assert!(
            b.cache
                .find_by(1, &key, 0, b.cache.now(), &mut own)
                .is_some()
        );
    }
    assert_eq!(b.cache.tally().split, [0; 2], "all are one run");
    // The kernel takes the entries away, as it does to see which pages are used, or as it wants the memory.
    let there = core::mem::take(&mut own.pages);
    for &key in &keys {
        b.cache.unmark(None, key.va_page..=key.va_page);
        assert!(
            b.cache
                .find_by(1, &key, 0, b.cache.now(), &mut own)
                .is_none()
        );
    }
    for &key in &keys {
        own.pages.insert(key.va_page, there[&key.va_page]);
        assert!(
            b.cache
                .find_by(1, &key, 0, b.cache.now(), &mut own)
                .is_some()
        );
    }
    // Each goes to those that have come, and the last is what is left of the old run.
    let tally = b.cache.tally();
    assert_eq!((tally.split, tally.slept), ([1, PAGES - 1], 0));
    let its = marks[1].iter();
    let has = its.filter(|mark| mark.load(Ordering::SeqCst) != 0).count();
    assert_eq!(has, 2);
    // What its table says of them all was noted as each came, so nobody has to look at them one by one.
    b.cache
        .forget(Some(1), SpaceId::COMMON..=SpaceId::COMMON, EVERYWHERE);
    let before = own.looks;
    let now = b.cache.now();
    assert!(b.cache.find_by(1, &keys[0], 0, now, &mut own).is_some());
    assert_eq!(own.looks, before);
}

/// Tables of a vCPU that something waits for, each time that it is asked.
struct Called<'a> {
    own: &'a mut Own,
    asked: usize,
}

impl Walks for Called<'_> {
    fn look(&mut self, pages: &mut [Asked]) {
        self.own.look(pages);
    }

    fn compare(&mut self, looks: &mut [Look]) {
        self.own.compare(looks);
    }

    fn is_called(&mut self) -> bool {
        self.asked += 1;
        true
    }
}

/// A program is gone that had a page at three addresses, and the next has it at a fourth.
#[test]
fn a_vcpu_that_is_called_puts_one_unused_copy_of_a_page_to_sleep() {
    for is_called in [false, true] {
        let (b, _) = marking();
        for n in 0..3 {
            let copy = key(2, B + n * PAGE);
            b.place(copy, &piece(0, 0)).unwrap();
            assert!(b.find(&copy, 0).is_some());
        }
        b.cache.forget(None, only(5), EVERYWHERE);
        for cpu in 0..2 {
            b.cache.quiet(cpu);
            b.cache.go_to(cpu, SpaceId(6));
        }
        let new = key(2, FAR);
        let mut own = Own {
            pages: [(new.va_page, (new.frame, new.frame))].into(),
            ..Own::default()
        };
        let mut called = Called {
            own: &mut own,
            asked: 0,
        };
        let walks: &mut dyn Walks = if is_called {
            &mut called
        } else {
            &mut *called.own
        };
        let found = b.cache.find_by(0, &new, 0, b.cache.now(), walks);
        assert!(found.is_none(), "no copy slept before");
        let asleep = b.cache.tally().asleep;
        assert_eq!(asleep, if is_called { 1 } else { 3 });
        assert_eq!(called.asked, usize::from(is_called));
    }
}

/// A library's page in 40 programs that run, each with it at an address of its own, and in one that ended, behind them all.
#[test]
fn a_copy_that_nobody_uses_is_found_behind_forty_in_use() {
    const RUN: u32 = 40;
    let (b, _) = marking();
    for n in 0..=RUN {
        b.cache.go_to(0, SpaceId(10 + n));
        // So far apart that they are of different runs.
        let copy = key(2, u64::from(8 + n) << 25);
        b.place(copy, &piece(0, 0)).unwrap();
        assert!(b.find(&copy, 0).is_some());
    }
    b.cache.forget(None, only(10 + RUN), EVERYWHERE);
    b.cache.go_to(0, SpaceId(5));
    (0..2).for_each(|cpu| b.cache.quiet(cpu));

    let new = key(2, FAR);
    assert!(b.find(&new, 0).is_none(), "no copy slept before");
    let tally = b.cache.tally();
    assert_eq!((tally.asleep, tally.copies), (1, [1, 41, 1]));
    (0..2).for_each(|cpu| b.cache.quiet(cpu));
    assert!(b.find(&new, 0).is_some());
    let tally = b.cache.tally();
    let has = (tally.taken_over, tally.asleep, tally.units);
    assert_eq!(has, (1, 0, u64::from(RUN) + 1));
}

/// Tables of a vCPU, and what another one does as it is at them for the `at`th time.
struct Meanwhile<'a> {
    own: Own,
    at: usize,
    act: Option<&'a mut dyn FnMut()>,
}

impl Meanwhile<'_> {
    fn comes(&mut self) {
        if self.at == 0
            && let Some(act) = self.act.take()
        {
            act();
        }
        self.at = self.at.saturating_sub(1);
    }
}

impl Walks for Meanwhile<'_> {
    fn look(&mut self, pages: &mut [Asked]) {
        self.comes();
        self.own.look(pages);
    }

    fn compare(&mut self, looks: &mut [Look]) {
        self.comes();
        self.own.compare(looks);
    }
}

/// Two programs have a page in common, and one of them has another behind it. A unit of the first goes there straight, and the other
/// program comes to it. While that one is at its tables somebody needs room: the unit goes, then the page that it leads to. The first
/// page stays, as it has another unit.
#[test]
fn a_unit_that_goes_as_a_vcpu_looks_at_its_tables_is_not_what_it_finds() {
    let mut led_there = 0;
    for times in 0.. {
        let (b, _) = marking();
        let (both, one) = (key(1, A), key(2, A + PAGE));
        for (key, unit) in [
            (both, piece(0, PAGE.cast_signed())),
            (both, piece(8, 0)),
            (one, piece(0, 0)),
        ] {
            let now = b.cache.now();
            b.cache.place(key, now, None, &image(&unit), &b.at).unwrap();
        }
        let tables = |table: u64, keys: &[Key]| Own {
            pages: keys
                .iter()
                .map(|key| (key.va_page, (key.frame, key.frame)))
                .collect(),
            table,
            ..Own::default()
        };
        let mut first = tables(1, &[both, one]);
        let mut find = |key: &Key| b.cache.find_by(0, key, 0, b.cache.now(), &mut first);
        let (from, to) = (find(&both).unwrap(), find(&one).unwrap());
        assert!(b.cache.link(b.asked(from), to));
        assert_eq!(jump(from.host + 3), to.host, "one run");
        b.cache.quiet(1);
        b.cache.go_to(1, SpaceId(6));
        let mut has_gone = false;
        let mut goes = || {
            for (key, unit) in [(both, from.unit), (one, to.unit)] {
                // While vCPU 1 has the lock nobody makes room.
                let Some(mut inner) = b.cache.inner.try_lock() else {
                    return;
                };
                b.cache.cut(&mut inner, key, Some(&[unit.slot]), Why::Code);
                has_gone = true;
            }
        };
        let mut second = Meanwhile {
            own: tables(2, &[both]),
            at: times,
            act: Some(&mut goes),
        };
        let found = b.cache.find_by(1, &both, 0, b.cache.now(), &mut second);
        // Where nothing went it finds the unit, and else nothing: what is left of the page isn't entered there.
        let is_through = second.act.is_some();
        let expected = (!has_gone).then_some(from);
        assert_eq!(found, expected, "at its tables for time {times}");
        if is_through {
            break;
        }
        // Later on it has seen that it lacks the other page, and that link goes to a gate.
        led_there += u32::from(has_gone && jump(from.host + 3) == to.host);
    }
    assert!(led_there > 0);
}

/// Why a vCPU that has got a mark goes to no unit that went before that, and empties its return stacks: here one would return there. A page goes
/// that leads to the gate of another, then that one goes too. The run that it was of is found by a program that has another page there.
#[test]
fn a_unit_that_is_gone_leads_past_a_gate_that_a_later_mark_opens() {
    let (b, marks) = marking();
    let [from, stays, goes] = [key(1, A), key(2, FAR), key(3, FAR + PAGE)];
    let to = goes.va_page - from.va_page;
    for (key, unit) in [
        (from, piece(0, to.cast_signed())),
        (stays, piece(0, 0)),
        (goes, piece(0, 0)),
    ] {
        let now = b.cache.now();
        b.cache.place(key, now, None, &image(&unit), &b.at).unwrap();
    }
    let [unit, _, there] = [from, stays, goes].map(|key| b.find(&key, 0).unwrap());
    assert!(b.cache.link(b.asked(unit), there));
    b.cache.quiet(1);
    b.cache.go_to(1, SpaceId(6));
    let look = |pages: &mut [Asked]| {
        for page in pages {
            page.found = (page.key != goes).then_some(Mapping::PAGE);
        }
    };
    let find = |key: &Key| b.cache.find(1, key, 0, b.cache.now(), look);
    assert!(find(&from).is_some());
    let (way, now) = (jump(unit.host + 3), b.cache.now());
    let (host, _, run) = gate(way);
    let opens = || marks[1][run.unwrap() as usize].load(Ordering::SeqCst) != 0;
    assert_eq!(host, there.host);
    for key in [from, goes] {
        let mut inner = b.cache.inner.lock();
        b.cache.cut(&mut inner, key, None, Why::Code);
    }
    assert!(!opens());
    assert!(find(&stays).is_some());
    assert_eq!((jump(unit.host + 3), gate(way).0), (way, there.host));
    assert!(opens());
    assert_ne!(
        b.cache.now(),
        now,
        "by that it knows that it has to be quiet"
    );
}

/// Something waits for the vCPU at every single look.
#[test]
fn a_vcpu_that_is_called_has_what_a_tlbi_took_again_some_at_a_time() {
    const RUNS: u64 = 300;
    let (b, marks) = marking_in(bench_of(1 << 20));
    let keys: Vec<Key> = (0..RUNS).map(|n| key(n + 1, A + (n << 25))).collect();
    let mut own = Own {
        pages: keys
            .iter()
            .map(|key| (key.va_page, (key.frame, key.frame)))
            .collect(),
        ..Own::default()
    };
    b.cache.go_to(1, SpaceId::own(1, 0));
    for &key in &keys {
        let (now, image) = (b.cache.now(), &image(&piece(0, 0)));
        b.cache.place(key, now, None, image, &b.at).unwrap();
        assert!(
            b.cache
                .find_by(1, &key, 0, b.cache.now(), &mut own)
                .is_some()
        );
    }
    let has = || {
        let its = marks[1].iter();
        its.filter(|mark| mark.load(Ordering::SeqCst) != 0).count() as u64
    };
    let range = A..=A + (RUNS << 25);
    let _: Moment = b.cache.forget(Some(1), SpaceId(0)..=SpaceId::GLOBAL, range);
    assert_eq!(has(), 0);
    own.same = 0;
    let mut called = Called {
        own: &mut own,
        asked: 0,
    };
    let mut before = 0;
    for turn in 1.. {
        b.cache.give_back_taken(1, &mut called);
        let now = has();
        assert!(now > before && now - before <= 64, "{before}, then {now}");
        assert!(called.asked <= turn, "it went on");
        before = now;
        if now == RUNS {
            break;
        }
    }
    // Nothing is looked at twice.
    assert_eq!(called.own.same as u64, RUNS);
}

/// Something waits for the vCPU at every single look.
#[test]
fn a_vcpu_that_is_called_has_the_pages_of_a_run_part_some_at_a_time() {
    const LEAVE: u64 = 6000;
    let (b, _) = marking_in(bench_of(1 << 21));
    // Only the kernel's runs have more than 1,024 pages.
    let kernel = |n| Key {
        ctx: Ctx::EL1,
        ..key(n + 1, A + n * PAGE)
    };
    let keys: Vec<Key> = (0..2 * LEAVE).map(kernel).collect();
    let [mut all, mut half] = [2 * LEAVE, LEAVE].map(|has| Own {
        table: has,
        pages: keys[..has as usize]
            .iter()
            .map(|key| (key.va_page, (key.frame, key.frame)))
            .collect(),
        ..Own::default()
    });
    let find = |cpu, key, walks: &mut dyn Walks| {
        let found = b.cache.find_by(cpu, key, 0, b.cache.now(), walks);
        found.is_some()
    };
    let image = image(&piece(0, 0));
    for key in &keys {
        let placed = b.cache.place(*key, b.cache.now(), None, &image, &b.at);
        assert!(placed.is_ok() && find(1, key, &mut all));
    }
    let number = |n: usize| b.cache.inner.lock().number(&keys[n]);
    let old = number(0);
    assert!((0..keys.len()).all(|n| number(n) == old), "all are one run");
    let mut called = Called {
        own: &mut half,
        asked: 0,
    };
    let (mut parted, mut times) = (0, 0);
    // It asks for another of its pages each time.
    while !find(0, &keys[times * 3], &mut called) {
        times += 1;
        assert_eq!(called.asked, 4 * times, "it stops soon");
        let before = core::mem::replace(&mut parted, b.cache.tally().split[1]);
        assert!((1..=4).contains(&(parted - before)), "{before} to {parted}");
        // Those that are still to leave are where it may not go, and whoever has found them all stays in all of them.
        let runs: Vec<_> = (LEAVE..2 * LEAVE).map(|n| number(n as usize)).collect();
        assert_eq!(
            runs.iter().filter(|&&run| run != old).count() as u64,
            parted
        );
        for run in runs.into_iter().chain([old]).collect::<BTreeSet<_>>() {
            assert_eq!([0, 1].map(|cpu| b.cache.may(cpu)(run)), [false, true]);
        }
        assert!(!find(0, &keys[LEAVE as usize + times], &mut *called.own));
        // What waited has the vCPU leave the cache.
        b.cache.quiet(0);
    }
    assert_eq!(b.cache.look_over_all(&b.at), None);
    assert_eq!(b.cache.tally().split[1], LEAVE);
    let stay = |n: u64| number(n as usize) == old;
    assert!((0..LEAVE).all(stay) && !(LEAVE..2 * LEAVE).any(stay));
    for n in (0..2 * LEAVE).step_by(97) {
        let found = [
            find(0, &keys[n as usize], &mut half),
            find(1, &keys[n as usize], &mut all),
        ];
        assert_eq!(found, [n < LEAVE, true], "page {n}");
    }
}

/// The first of some pages that leave a run together gets a run of its own, where the others follow. Between two of them the cache's lock is free.
/// There the first one goes, and its run with it, and a page of another program gets a run. That may not have the number that the others go to.
#[test]
fn pages_that_follow_another_to_a_run_that_has_ended_come_to_no_other_programs() {
    struct Between<'a> {
        own: Own,
        act: Option<Box<dyn FnOnce() + 'a>>,
    }
    impl Walks for Between<'_> {
        fn look(&mut self, pages: &mut [Asked]) {
            self.own.look(pages);
        }
        fn compare(&mut self, looks: &mut [Look]) {
            self.own.compare(looks);
        }
        fn is_called(&mut self) -> bool {
            if let Some(act) = self.act.take() {
                act();
            }
            false
        }
    }
    let (b, _) = marking();
    // It is quiet all the time, so nobody waits for it.
    b.cache.away(2);
    let keys: [Key; 6] = core::array::from_fn(|n| key(n as u64 + 1, A + n as u64 * PAGE));
    let other = key(9, A);
    let program = |keys: &[Key], alone| Own {
        table: keys.len() as u64,
        pages: keys
            .iter()
            .map(|key| (key.va_page, (key.frame, key.frame)))
            .collect(),
        alone,
        ..Own::default()
    };
    let find = |cpu, key: &Key, walks: &mut dyn Walks| {
        let found = b.cache.find_by(cpu, key, 0, b.cache.now(), walks);
        found.is_some()
    };
    let image = image(&piece(0, 0));
    let place = |key: Key| {
        let placed = b.cache.place(key, b.cache.now(), None, &image, &b.at);
        assert!(placed.is_ok());
    };
    let number = |key: &Key| b.cache.inner.lock().number(key);
    let mut all = program(&keys, false);
    for key in &keys {
        place(*key);
        assert!(find(1, key, &mut all));
    }
    place(other);
    let old = number(&keys[0]);
    assert!(keys.iter().all(|key| number(key) == old), "one run");
    let act = || {
        let first = keys.iter().find(|key| number(key) != old);
        b.cache.drop_frame(first.expect("one has left").frame);
        b.cache.go_to(1, SpaceId(6));
        b.cache.quiet(1);
        assert!(find(1, &other, &mut program(&[other], true)));
    };
    let mut walks = Between {
        own: program(&keys[..3], false),
        act: Some(Box::new(act)),
    };
    assert!(find(0, &keys[0], &mut walks));
    assert!(walks.act.is_none(), "somebody came between");
    assert!(number(&other).is_some());
    for key in &keys {
        assert_ne!(number(key), number(&other), "{key:x?}");
    }
    assert_eq!(b.cache.look_over_all(&b.at), None);
}

#[test]
fn a_page_beside_that_another_vcpu_does_not_find_gets_a_run_of_its_own() {
    let (b, _) = marking();
    let far = piece(0, A.wrapping_sub(B).cast_signed());
    let beside = b.place(key(2, B), &far).unwrap();
    let to = b.place(key(1, A), &piece(0, 0)).unwrap();
    let exit = b.asked(beside);
    assert!(b.cache.link(exit, to));
    assert_eq!(jump(beside.host + 3), to.host, "one run");
    let only_one = |pages: &mut [Asked]| {
        for page in pages {
            page.found = (page.key.frame == 2).then_some(Mapping::PAGE);
        }
    };
    let found = b.cache.find(1, &key(2, B), 0, b.cache.now(), only_one);
    assert_eq!(found, Some(beside));
    assert_eq!(
        gate(jump(beside.host + 3)),
        (to.host, A, Some(0)),
        "it would be led there"
    );
    // SAFETY: no unit is freed here.
    let others = unsafe { b.cache.follow(1, exit) };
    assert_eq!(others, Some((A, None)));
    assert_eq!(
        b.follow(exit),
        Some((A, Some(to))),
        "who had found both has both"
    );
    let tally = b.cache.tally();
    assert_eq!((tally.split[0], tally.asleep), (1, 0));
}

#[test]
fn a_page_that_comes_to_a_run_is_led_to_straight_once_nobody_is_there_who_has_not_found_it() {
    let (b, marks) = marking();
    let from = b
        .place(key(2, B), &piece(0, A.wrapping_sub(B) as i64))
        .unwrap();
    let walk = |cpu, page: Key| b.cache.find(cpu, &page, 0, b.cache.now(), all).unwrap();
    walk(1, key(2, B));
    let to = b.place(key(1, A), &piece(0, 0)).unwrap();
    assert_eq!(
        marks[1][0].load(Ordering::SeqCst),
        0,
        "it has not found this one"
    );
    assert!(b.cache.link(b.asked(from), to));
    assert_eq!(gate(jump(from.host + 3)), (to.host, A, Some(0)));
    b.cache.quiet(0);
    b.place(key(3, FAR), &piece(0, 0)).unwrap();
    assert_ne!(jump(from.host + 3), to.host, "vCPU 1 may be there still");
    b.cache.quiet(1);
    b.place(key(4, FAR), &piece(0, 0)).unwrap();
    assert_eq!(jump(from.host + 3), to.host);
}

/// It may have fetched the jump as it was, and nobody would wait for it any more.
#[test]
fn a_vcpu_that_goes_in_takes_in_what_was_changed_and_must_not_run_as_it_was() {
    let (b, _) = marking();
    let from = b.place(key(1, A), &piece(0, (B - A) as i64)).unwrap();
    let to = b.place(key(2, B), &piece(0, 0)).unwrap();
    let exit = b.asked(from);
    let (level, at) = b.cache.place_of(exit).unwrap();
    let goes_straight = || jump(from.host + 3) == to.host;
    let takes_in = || b.cache.fresh.take_in(2);
    // So that no gate has to be written.
    assert!(b.cache.enter(b.table(), to));
    takes_in();
    assert!(b.cache.link(exit, to) && goes_straight());
    assert!(!takes_in(), "whoever asks for the link still, is right");

    b.cache.inner.lock().bend(level, at);
    assert!(!goes_straight() && takes_in(), "a link goes to a gate");
    let is_turned = |inner: &mut Inner| inner.go_straight(level, at, &b.cache.moments);
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    assert!(is_turned(&mut b.cache.inner.lock()) && goes_straight());
    assert!(!takes_in(), "who goes by the gate is right too");
    b.cache.inner.lock().bend(level, at);
    takes_in();

    let mut inner = b.cache.inner.lock();
    let number = inner.number(&key(2, B)).unwrap();
    inner.renumber(&key(2, B), number, number + 1);
    let its_gate = jump(from.host + 3);
    assert_eq!(gate(its_gate), (to.host, B, Some(number + 1)));
    assert!(takes_in(), "a gate asks for another mark");
    inner.renumber(&key(2, B), number + 1, number);
    drop(inner);
    takes_in();

    b.cache.drop_frame(2);
    b.asked(from);
    assert!(takes_in(), "a link is cut");
}

#[test]
fn a_page_that_many_links_lead_to_is_led_to_straight_by_some_at_a_time() {
    let (b, _) = marking_in(bench_of(1 << 16));
    let count = 2 * AT_ONCE + 10;
    let to_there = A.wrapping_sub(B) as i64;
    let from: Vec<Found> = (0..count as u32)
        .map(|n| b.place(key(2, B), &piece(2 * n, to_there)).unwrap())
        .collect();
    let walk = b.cache.find(1, &key(2, B), 0, b.cache.now(), all);
    assert!(walk.is_some());
    let to = b.place(key(1, A), &piece(0, 0)).unwrap();
    for &from in &from {
        assert!(b.cache.link(b.asked(from), to));
    }
    let straight = || {
        let is_straight = |from: &&Found| jump(from.host + 3) == to.host;
        from.iter().filter(is_straight).count()
    };
    assert_eq!(straight(), 0);
    (0..2).for_each(|cpu| b.cache.quiet(cpu));
    let mut goes_on = true;
    while goes_on {
        let before = straight();
        goes_on = b.cache.reclaim(&mut b.cache.inner.lock());
        assert!(straight() - before <= AT_ONCE);
    }
    assert_eq!(straight(), count);
}

/// As with a function of a library that all programs call.
#[test]
fn links_to_a_page_that_stay_as_they_are_are_looked_at_once_each_though_some_go_meanwhile() {
    let (b, _) = marking_in(bench_of(1 << 18));
    let of_run = b
        .place(key(2, B), &piece(0, A.wrapping_sub(B) as i64))
        .unwrap();
    assert!(b.cache.find(1, &key(2, B), 0, b.cache.now(), all).is_some());
    let to = b.place(key(1, A), &piece(0, 0)).unwrap();
    // The last of all to be looked at.
    assert!(b.cache.link(b.asked(of_run), to));
    let count = 20 * AT_ONCE as u32;
    for n in 0..count {
        let page = u64::from(n % 2);
        let page = key(3 + page, FAR + page * PAGE);
        let by = A.wrapping_sub(page.va_page) as i64;
        let from = b.place(page, &piece(2 * n, by)).unwrap();
        assert!(b.cache.link(b.asked(from), to));
    }
    (0..2).for_each(|cpu| b.cache.quiet(cpu));
    let mut calls = 0;
    let mut goes_on = true;
    while goes_on {
        if calls == 3 {
            b.cache.drop_frame(3);
            (0..2).for_each(|cpu| b.cache.quiet(cpu));
        }
        let mut inner = b.cache.inner.lock();
        inner.links.looks.set(0);
        goes_on = b.cache.reclaim(&mut inner);
        let looks = inner.links.looks.get();
        assert!(looks <= 8 * AT_ONCE, "{looks} looks in call {calls}");
        calls += 1;
    }
    assert!(calls > 10);
    assert_eq!(jump(of_run.host + 3), to.host);
}

#[test]
fn a_page_that_is_dropped_again_and_again_is_looked_at_once_and_no_other_page_is() {
    let (b, _) = marking();
    let pages = [key(1, A), key(2, B), key(3, FAR)];
    for page in pages {
        b.place(page, &piece(0, 0)).unwrap();
    }
    let before = b.cache.tally().asks;
    for _ in 0..100 {
        b.cache.unmark(None, A..=A);
    }
    assert!(b.find(&pages[1], 0).is_some());
    let mut after = before;
    after[2].0 += 1;
    // It, and the page that was asked for.
    after[2].1 += 2;
    assert_eq!(b.cache.tally().asks, after);
    // Once somebody has read that, it is news again.
    b.cache.unmark(None, A..=A);
    let elsewhere = |pages: &mut [Asked]| {
        for page in pages {
            page.found = (page.key != key(1, A)).then_some(Mapping::PAGE);
        }
    };
    let found = b.cache.find(0, &pages[1], 0, b.cache.now(), elsewhere);
    assert!(found.is_some());
    let tally = b.cache.tally();
    assert_eq!(
        (tally.split[0], tally.asleep),
        (0, 1),
        "it is not there any more"
    );
}

/// As a kernel does with a library's, to see which are in use: some lose their access flag, and are soon run again.
#[test]
fn pages_that_a_kernel_takes_away_come_back_to_their_run() {
    let (b, _) = marking();
    let pages = [key(1, A), key(2, B), key(3, B + PAGE)];
    let units = pages.map(|page| b.place(page, &piece(0, 0)).unwrap());
    let run = || pages.map(|page| b.cache.inner.lock().number(&page));
    let before = run();
    assert!(before.iter().all(|number| *number == before[0]));
    for (gone, unit) in pages.iter().zip(units) {
        for beside in pages.iter().filter(|page| *page != gone) {
            b.cache.unmark(None, gone.va_page..=gone.va_page);
            let others = |pages: &mut [Asked]| {
                for page in pages {
                    page.found = (page.key != *gone).then_some(Mapping::PAGE);
                }
            };
            for cpu in [0, 1] {
                let found = b.cache.find(cpu, beside, 0, b.cache.now(), others);
                assert!(found.is_some());
            }
            assert_eq!(b.cache.tally().asleep, 1);
            for cpu in [1, 0] {
                let found = b.cache.find(cpu, gone, 0, b.cache.now(), all);
                let host = found.map(|found| found.host);
                assert_eq!(host, Some(unit.host), "it has the units that it had");
            }
        }
    }
    assert_eq!((run(), b.cache.tally().split), (before, [0; 2]));
}

/// As many as the run's log has room for and more, some named one by one and some by one `TLBI`.
#[test]
fn of_many_pages_that_a_kernel_takes_away_none_gets_a_run_of_its_own() {
    const PAGES: u64 = 110;
    let (b, _) = marking_in(bench_of(1 << 18));
    let page = |n: u64| key(n + 1, A + n * PAGE);
    for n in 0..PAGES {
        b.place(page(n), &piece(0, 0)).unwrap();
    }
    let run = || (0..PAGES).map(|n| b.cache.inner.lock().number(&page(n)));
    let before: Vec<_> = run().collect();
    assert!(before.iter().all(|number| *number == before[0]));
    for n in (5..=24).chain(40..=54) {
        b.cache.unmark(None, page(n).va_page..=page(n).va_page);
    }
    b.cache.unmark(None, page(25).va_page..=page(39).va_page);
    // Of the first ones that a vCPU looks at some stand, or it would look no further.
    let others = |pages: &mut [Asked]| {
        for page in pages {
            let is_gone = (6..=55).contains(&page.key.frame);
            page.found = (!is_gone).then_some(Mapping::PAGE);
        }
    };
    let found = b.cache.find(0, &page(0), 0, b.cache.now(), others);
    assert!(found.is_some());
    let tally = b.cache.tally();
    assert_eq!((tally.asleep, tally.split), (50, [0; 2]));
    for n in 0..PAGES {
        let found = b.cache.find(0, &page(n), 0, b.cache.now(), all);
        assert!(found.is_some());
    }
    assert!(run().eq(before));
}

/// A program of 40 pages, each of which leads to the next, and whose exits are linked. vCPUs 0 and 1 have found them all, and then
/// it has ended.
pub(crate) fn ended(b: &Bench) -> (Vec<Key>, Vec<Found>) {
    let keys: Vec<Key> = (0..40).map(|n| key(n + 1, A + n * PAGE)).collect();
    let goes_on = piece(0, PAGE.cast_signed());
    let units: Vec<Found> = keys
        .iter()
        .map(|key| b.place(*key, &goes_on).unwrap())
        .collect();
    assert!(b.cache.find(1, &keys[0], 0, b.cache.now(), all).is_some());
    for pair in units.windows(2) {
        assert!(b.cache.link(b.asked(pair[0]), pair[1]));
        assert_eq!(jump(pair[0].host + 3), pair[1].host, "one run");
    }
    b.cache.forget(None, only(5), EVERYWHERE);
    (keys, units)
}

/// vCPU `cpu` comes to page `at` of a program, whose tables lead to no more than those before it by now.
pub(crate) fn comes(b: &Bench, cpu: usize, keys: &[Key], at: usize) -> Option<Found> {
    let there = |pages: &mut [Asked]| {
        for page in pages {
            page.found = (page.key <= keys[at]).then_some(Mapping::PAGE);
        }
    };
    b.cache.find(cpu, &keys[at], 0, b.cache.now(), there)
}

/// As those of a program do that begins again. The last one stays where all were.
#[test]
fn pages_that_come_back_one_by_one_are_together_again_and_linked_as_they_were() {
    let (b, _) = marking_in(bench_of(1 << 18));
    let (keys, units) = ended(&b);
    for (at, unit) in units.iter().enumerate() {
        assert_eq!(comes(&b, 0, &keys, at), Some(*unit));
    }
    assert_eq!(b.cache.tally().asleep, 0);
    let number = |at: usize| b.cache.inner.lock().number(&keys[at]);
    assert!((0..39).all(|at| number(at) == number(0)) && number(39) != number(0));
    let host = |at: usize| jump(units[at].host + 3);
    // vCPU 1 may still be in any page as it found them all.
    let new = b.place(keys[0], &piece(8, PAGE.cast_signed())).unwrap();
    assert!(b.cache.link(b.asked(new), units[1]));
    assert_eq!(
        gate(jump(new.host + 3)).0,
        units[1].host,
        "nor here straight"
    );
    b.cache.quiet(0);
    b.cache.reclaim(&mut b.cache.inner.lock());
    for pair in 0..39 {
        let (to, pc, run) = gate(host(pair));
        assert_eq!((to, pc), (units[pair + 1].host, keys[pair + 1].va_page));
        assert_eq!(run, number(pair + 1), "{pair}");
    }
    b.cache.quiet(1);
    while b.cache.reclaim(&mut b.cache.inner.lock()) {}
    assert!((0..38).all(|at| host(at) == units[at + 1].host));
    assert_ne!(host(38), units[39].host, "another run");
}

#[test]
fn whoever_finds_a_page_that_comes_back_keeps_the_mark_of_its_run_and_others_lose_it() {
    let (b, marks) = marking_in(bench_of(1 << 18));
    let (keys, _) = ended(&b);
    let asks = || {
        b.cache
            .tally()
            .asks
            .map(|(times, _)| times)
            .iter()
            .sum::<u64>()
    };
    let before = asks();
    assert!(comes(&b, 0, &keys, 0).is_some());
    assert_eq!(asks() - before, 2, "of the old run, and of its own");
    for at in 1..5 {
        assert!(comes(&b, 0, &keys, at).is_some());
    }
    assert!(comes(&b, 1, &keys, 4).is_some());
    let run = b.cache.inner.lock().number(&keys[0]).unwrap() as usize;
    let has = || [0, 1].map(|cpu| marks[cpu][run].load(Ordering::SeqCst) != 0);
    // As a gate reads them.
    let open = has()[0];
    assert_eq!(has(), [open; 2]);
    let before = b.cache.tally().asks;
    assert!(comes(&b, 0, &keys, 5).is_some());
    assert_eq!(b.cache.inner.lock().number(&keys[5]), Some(run as u32));
    assert_eq!(has(), [open, !open]);
    let after = b.cache.tally().asks;
    let asked: u64 = before
        .iter()
        .zip(after)
        .map(|(before, after)| after.0 - before.0)
        .sum();
    assert_eq!(asked, 1, "only of the run that the page was in");
    // It has one page to look at, and then has it again.
    assert!(comes(&b, 1, &keys, 5).is_some());
    assert_eq!(has(), [open; 2]);
}

#[test]
fn what_a_range_takes_of_a_program_that_came_back_page_by_page_it_has_again_by_one_look() {
    let (b, marks) = marking_in(bench_of(1 << 18));
    let (keys, _) = ended(&b);
    let mut own = Own {
        alone: true,
        ..Own::default()
    };
    for key in &keys[..5] {
        own.pages.insert(key.va_page, (key.frame, key.frame));
        let found = b.cache.find_by(0, key, 0, b.cache.now(), &mut own);
        assert!(found.is_some());
    }
    let run = b.cache.inner.lock().number(&keys[0]).unwrap() as usize;
    let mark = || marks[0][run].load(Ordering::SeqCst);
    let open = mark();
    let its = keys[0].va_page..=keys[4].va_page;
    b.cache.forget(Some(0), SpaceId(0)..=SpaceId::GLOBAL, its);
    assert_ne!(mark(), open);
    (own.looks, own.same) = (0, 0);
    b.cache.give_back_taken(0, &mut own);
    assert_eq!((mark(), own.looks, own.same), (open, 0, 1));
}

/// A `TLBI` of the program's comes while the vCPU walks to the page that is about to come to its run.
#[test]
fn a_vcpu_that_was_made_to_forget_as_it_found_a_page_that_comes_back_looks_at_its_run_again() {
    let (b, marks) = marking_in(bench_of(1 << 18));
    let (keys, _) = ended(&b);
    for at in 0..5 {
        assert!(comes(&b, 0, &keys, at).is_some());
    }
    let run = b.cache.inner.lock().number(&keys[0]).unwrap();
    let from = b.cache.inner.lock().number(&keys[5]).unwrap();
    let alone = split(b.cache.runs.as_ref().unwrap(), from, vec![keys[5]]);
    let parting = alone.unwrap().found_by(0, run);
    let mark = || marks[0][run as usize].load(Ordering::SeqCst);
    let open = mark();
    let mut late = |pages: &mut [Asked]| {
        b.cache.forget(Some(0), only(5), EVERYWHERE);
        all(pages);
    };
    let mut inner = b.cache.inner.lock();
    let others = b.cache.part_on(&mut inner, parting, &mut Looks(&mut late));
    assert!(others.is_none());
    assert_eq!(inner.number(&keys[5]), Some(run));
    assert_ne!(mark(), open);
}

/// Now its tables lead there by 2 MiB in one entry, and a `TLBI` names another address of these.
#[test]
fn a_page_that_comes_back_by_a_larger_mapping_is_named_by_every_address_of_that() {
    let (b, marks) = marking_in(bench_of(1 << 18));
    let (keys, _) = ended(&b);
    assert!(comes(&b, 0, &keys, 0).is_some());
    let by = |pages: &mut [Asked]| {
        for page in pages {
            page.found = (page.key <= keys[1]).then_some(Mapping {
                bits: 21,
                ..Mapping::PAGE
            });
        }
    };
    let walk = |b: &Bench| b.cache.find(0, &keys[1], 0, b.cache.now(), by);
    assert!(walk(&b).is_some());
    let run = b.cache.inner.lock().number(&keys[1]).unwrap() as usize;
    let mark = || marks[0][run].load(Ordering::SeqCst);
    let open = mark();
    let beside = keys[1].va_page + (1 << 20);
    b.cache.unmark(Some(&only(5)), beside..=beside);
    assert_ne!(mark(), open);
}

/// Another program has begun and ended since, and its vCPU is still in one of the pages that haven't come back.
#[test]
fn a_page_that_comes_back_is_led_to_straight_once_whoever_left_its_old_run_last_was_quiet() {
    let (b, _) = marking_in(bench_of(1 << 18));
    let (keys, units) = ended(&b);
    let quiet = |cpu| {
        b.cache.quiet(cpu);
        while b.cache.reclaim(&mut b.cache.inner.lock()) {}
    };
    for at in 0..3 {
        assert!(comes(&b, 0, &keys, at).is_some());
    }
    (0..2).for_each(quiet);
    let host = |at: usize| jump(units[at].host + 3);
    assert_eq!(host(1), units[2].host);
    b.cache.go_to(1, SpaceId(6));
    assert!(b.cache.find(1, &keys[3], 0, b.cache.now(), all).is_some());
    b.cache.forget(None, only(6), EVERYWHERE);
    assert!(comes(&b, 0, &keys, 3).is_some());
    quiet(0);
    assert_eq!(gate(host(2)).0, units[3].host);
    quiet(1);
    assert_eq!(host(2), units[3].host);
}

/// The kernel takes its entry away as the vCPU has found it and is about to have it come to its run.
#[test]
fn a_page_that_is_gone_again_before_it_comes_to_the_vcpus_run_stays_where_it_was() {
    let (b, _) = marking_in(bench_of(1 << 18));
    let (keys, _) = ended(&b);
    for at in 0..5 {
        assert!(comes(&b, 0, &keys, at).is_some());
    }
    let number = || b.cache.inner.lock().number(&keys[5]);
    let (before, mut looks) = (number(), 0);
    let once = |pages: &mut [Asked]| {
        looks += 1;
        for page in pages {
            page.found = (looks == 1 && page.key == keys[5]).then_some(Mapping::PAGE);
        }
    };
    let found = b.cache.find(0, &keys[5], 0, b.cache.now(), once);
    assert_eq!((found, number()), (None, before));
}

/// Programs have the page for themselves, and this one as all have it.
#[test]
fn a_page_that_comes_back_by_a_global_mapping_is_with_those_that_all_programs_have() {
    let (b, _) = marking_in(bench_of(1 << 18));
    let (keys, units) = ended(&b);
    let global = |pages: &mut [Asked]| {
        for page in pages {
            page.found = (page.key == keys[3]).then_some(Mapping {
                global: true,
                ..Mapping::PAGE
            });
        }
    };
    let found = b.cache.find(0, &keys[3], 0, b.cache.now(), global);
    assert_eq!(found.map(|found| found.pc), Some(units[3].pc));
    // Of another program.
    b.cache.go_to(1, SpaceId(6));
    let run = b.cache.inner.lock().number(&keys[3]).unwrap();
    b.cache.go_to(0, SpaceId(6));
    assert!(b.cache.runs.as_ref().unwrap().has(0, run));
}

/// A kernel took a page of a library away from one of two programs, and they run by turns. Each finds what it found the last time.
#[test]
fn a_page_that_one_program_has_and_another_does_not_parts_from_the_others_once() {
    let (b, _) = marking();
    let pages = [key(1, A), key(2, B), key(3, B + PAGE)];
    for page in pages {
        b.place(page, &piece(0, 0)).unwrap();
    }
    let without = |pages: &mut [Asked]| {
        for page in pages {
            page.found = (page.key != key(2, B)).then_some(Mapping::PAGE);
        }
    };
    let mut told = Vec::new();
    for time in 0..20 {
        if time == 0 {
            b.cache.unmark(None, B..=B);
        }
        b.cache.go_to(0, SpaceId(6));
        for page in [pages[0], pages[2]] {
            let found = b.cache.find(0, &page, 0, b.cache.now(), without);
            assert!(found.is_some());
        }
        b.cache.go_to(0, SpaceId(5));
        for page in pages {
            let found = b.cache.find(0, &page, 0, b.cache.now(), all);
            assert!(found.is_some());
        }
        let tally = b.cache.tally();
        told.push((tally.slept, tally.split, tally.asks));
    }
    let (slept, split, _) = told[19];
    assert_eq!((slept, split[0]), (1, 1), "it slept once, and then left");
    assert!(told[2..].iter().all(|now| *now == told[2]), "{told:?}");
}

/// A vCPU may be in a page from before it slept. It has not found the run that the page wakes in.
#[test]
fn a_page_that_wakes_leads_to_its_run_straight_once_nobody_is_in_it_from_before() {
    let (b, _) = marking();
    let leads_to_a = piece(0, A.wrapping_sub(B).cast_signed());
    let from = b.place(key(2, B), &leads_to_a).unwrap();
    let exit = b.asked(from);
    let its = b.cache.find(1, &key(2, B), 0, b.cache.now(), all);
    assert_eq!(its, Some(from));
    b.cache.drop_frame(2);
    let to = b.place(key(1, A), &piece(0, 0)).unwrap();
    assert!(!b.cache.link(exit, to), "nobody knows where it will wake");
    b.cache.compare(2, b.cache.now(), &WORDS);
    assert_eq!(
        b.find(&key(2, B), 0).map(|found| found.host),
        Some(from.host)
    );
    assert!(b.cache.link(exit, to));
    assert_eq!(gate(jump(from.host + 3)).0, to.host, "vCPU 1 may be in it");
    (0..2).for_each(|cpu| b.cache.quiet(cpu));
    b.place(key(4, FAR), &piece(0, 0)).unwrap();
    assert_eq!(jump(from.host + 3), to.host);
}

/// As the first link was made, somebody might still come to the page who had not found it. Then it slept, and went on at another place.
#[test]
fn a_page_that_slept_before_its_links_were_straight_gets_straight_ones_as_it_wakes_elsewhere() {
    const MOVED: Key = key(2, B + PAGE);
    let (b, _) = marking();
    let leads_to_a = piece(0, A.wrapping_sub(B).cast_signed());
    let first = b.place(key(2, B), &leads_to_a).unwrap();
    let its = b.cache.find(1, &key(2, B), 0, b.cache.now(), all);
    assert_eq!(its, Some(first));
    let to = b.place(key(1, A), &piece(0, 0)).unwrap();
    assert!(b.cache.link(b.asked(first), to));
    assert_ne!(jump(first.host + 3), to.host, "vCPU 1 may be in it");
    b.cache.drop_frame(2);
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    b.place(key(4, FAR), &piece(0, 0)).unwrap();
    b.cache.compare(2, b.cache.now(), &WORDS);
    // It is this very one, and only its address is another. Its exit is as far from there as it was.
    let moved = b.find(&MOVED, 0).unwrap();
    assert_eq!(moved.host, first.host);
    assert_eq!(b.cache.find(1, &MOVED, 0, b.cache.now(), all), Some(moved));
    let next = b.place(key(1, A + PAGE), &piece(0, 0)).unwrap();
    assert!(b.cache.link(b.asked(moved), next));
    assert_ne!(jump(moved.host + 3), next.host, "somebody may be there");
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    b.place(key(5, FAR), &piece(0, 0)).unwrap();
    assert_eq!(jump(moved.host + 3), next.host);
}

/// Four vCPUs that bring in pages of the file ask for each of them first, and would wait for each other.
#[test]
fn a_page_of_a_frame_that_has_none_is_told_without_the_lock() {
    let (b, _) = marking();
    b.place(key(1, A), &piece(0, 0)).unwrap();
    let held = b.cache.inner.lock();
    let new = key(PAGE, B);
    std::thread::scope(|scope| {
        let asks = scope.spawn(|| {
            let found = b.cache.find(0, &new, 0, b.cache.now(), all).is_some();
            (found, b.cache.digest(&new).is_some())
        });
        let end = Instant::now() + Duration::from_secs(10);
        while !asks.is_finished() && Instant::now() < end {
            std::thread::yield_now();
        }
        let is_done = asks.is_finished();
        drop(held);
        assert!(is_done, "it waits for the lock");
        assert_eq!(asks.join().unwrap(), (false, false));
    });
}

/// A unit has the gate of its first entry from the start, if its page has a run: nobody knows of the unit until the gate is right.
#[test]
fn a_unit_whose_page_comes_to_another_run_as_it_is_written_gets_a_gate_of_that_one() {
    const PLACE: Key = key(2, B);
    fn find(b: &Bench, word: u32, is_common: bool) -> Option<Found> {
        b.cache.find(0, &PLACE, word, b.cache.now(), |pages| {
            for page in pages {
                page.found = Some(Mapping {
                    global: is_common,
                    ..Mapping::PAGE
                });
            }
        })
    }
    struct Moves<'a>(&'a Bench, bool);
    impl Addresses for Moves<'_> {
        fn gates(&self, ctx: Ctx) -> Option<Gates> {
            self.0.at.gates(ctx)
        }
        fn stub(&self, stub: Stub, ctx: Ctx) -> Option<u64> {
            self.0.at.stub(stub, ctx)
        }
        /// This is asked when the gate is written already.
        fn known(&self, id: u32, ctx: Ctx) -> Option<u64> {
            if self.1 {
                // What is one program's own leaves the run that all have in common.
                let cache = &self.0.cache;
                cache.forget(Some(0), SpaceId(0)..=SpaceId::GLOBAL, B..=B);
                assert!(find(self.0, 0, false).is_some());
            }
            self.0.at.known(id, ctx)
        }
    }
    for moves in [false, true] {
        let (b, _) = marking();
        let place = |unit: &Unit, at: &dyn Addresses| {
            let now = b.cache.now();
            b.cache.place(PLACE, now, None, &image(unit), at).unwrap().0
        };
        let number = |unit: UnitId| b.cache.inner.lock().placed.run(unit.slot);
        let first = place(&piece(0, 0), &b.at);
        assert!(find(&b, 0, true).is_some());
        let before = number(first);
        let mut unit = piece(1, 0);
        unit.code.extend([0; 8]);
        unit.relocs = vec![Reloc::Known { at: 8, id: 0 }];
        let second = place(&unit, &Moves(&b, moves));
        assert_eq!(number(second) != before, moves);
        let found = find(&b, 1, !moves).unwrap();
        assert!(found.unit == second && b.cache.enter(b.table(), found));
        let its_gate = b.cache.look_up(b.table(), found.pc).unwrap();
        assert_eq!(gate(its_gate), (found.host, B + 4, number(second)));
        assert_eq!(its_gate, found.host - u64::from(FRONT_GATE_LEN));
    }
}

#[test]
fn a_page_that_moves_gets_gates_anew_and_a_run_gives_its_number_back_last() {
    let (b, marks) = marking();
    b.cache.away(1);
    let number = |found: Found| b.cache.inner.lock().placed.run(found.unit.slot);
    let other = b.place(key(3, FAR), &piece(0, 0)).unwrap();
    let mut unit = piece(0, 0);
    unit.code.extend([0; 8]);
    unit.relocs = vec![Reloc::GuestPc { at: 8, add: 4 }];
    let to = b.place(key(2, B), &unit).unwrap();
    assert!(b.cache.enter(b.table(), to));
    let its_gate = b.cache.look_up(b.table(), B).unwrap();
    assert_eq!(gate(its_gate), (to.host, B, Some(1)));

    // The program ends, and one that has the page at another address asks for it once nobody can be there: it moves.
    let new = key(2, FAR + PAGE);
    assert_eq!(b.find(&new, 0), None, "somebody has it");
    b.cache.forget(None, only(5), EVERYWHERE);
    assert_eq!(b.find(&new, 0), None, "vCPU 0 may be there");
    b.cache.quiet(0);
    b.cache.go_to(0, SpaceId(6));
    assert_eq!(b.find(&new, 0), None, "it falls asleep");
    // The number of its run is another's only once no vCPU can be on its way to it.
    let early = b.place(key(4, A), &piece(0, 0)).unwrap();
    b.cache.quiet(0);
    b.cache.go_in(2);
    let there = b.find(&new, 0).unwrap();
    assert_eq!((there.host, there.pc), (to.host, FAR + PAGE));
    assert!(b.cache.fresh.take_in(2), "its addresses were written anew");
    let late = b.place(key(5, 2 * FAR), &piece(0, 0)).unwrap();
    assert_eq!(b.cache.look_up(b.table(), B), None);
    assert!(b.cache.enter(b.table(), there));
    let its_gate = b.cache.look_up(b.table(), FAR + PAGE).unwrap();
    assert_eq!((gate(its_gate).0, gate(its_gate).1), (to.host, FAR + PAGE));
    assert_eq!(gate(its_gate).2, number(there));
    assert_eq!(number(there), number(other), "it stands there as well");
    assert_ne!(number(early), Some(1));
    assert_eq!(number(late), Some(1));
    let its = number(there).unwrap() as usize;
    assert_eq!(marks[0][its].load(Ordering::SeqCst), 1);
}

/// A program begins at another address each time. Beside it a vCPU computes, and is quiet only when it is asked.
#[test]
fn a_program_that_begins_again_finds_its_units_though_a_vcpu_never_leaves_its_code() {
    let (b, _) = marking();
    b.cache.away(1);
    b.cache.quiet(2);
    b.cache.go_to(2, SpaceId(6));
    b.cache.go_in(2);
    let (mut made, mut asked, mut takes) = (0, Vec::new(), 0);
    for round in 0..40 {
        let new = key(2, A + round * PAGE);
        b.cache.quiet(0);
        let before = b.cache.inner.watch.times();
        let found = b.find(&new, 0);
        takes = b.cache.inner.watch.times() - before;
        if found.is_none() {
            b.place(new, &piece(0, 0)).unwrap();
            made += 1;
        }
        let moment = b.cache.forget(None, only(5), EVERYWHERE);
        b.cache.quiet(0);
        // As a monitor's `dsb` does: if all have let go it asks nobody.
        let asks = !b.cache.let_go(moment);
        asked.push(asks);
        if asks {
            let (who, _) = b.cache.who_is_behind(moment);
            assert_eq!(who, 1 << 2, "the one that computes");
            b.cache.quiet(2);
        }
        assert!(b.cache.let_go(moment));
    }
    assert!(!asked[0], "nobody could have used anything again");
    assert!(made <= 5, "{made} times");
    assert_eq!(b.cache.tally().taken_over, 40 - made);
    // One page came from the last address but one, and the last one's fell asleep. Others can have the lock in between.
    assert!(takes >= 3, "the lock was taken {takes} times");
}

/// Where a unit's code has ARM addresses is said by the end of its notes, and by the notes themselves if there are too many.
#[test]
fn a_moved_units_addresses_all_go_up_however_many_there_are() {
    for count in [0, 1, 40, 70_000_u32] {
        let (b, _) = marking_in(bench_of(1 << 20));
        let old = key(2, B);
        let mut unit = piece(0, 8);
        unit.code.resize(8 + 8 * count as usize, 0);
        let pc = |n: u32| Reloc::GuestPc {
            at: 8 + 8 * n,
            add: (n % 16).into(),
        };
        unit.relocs = (0..count).map(pc).collect();
        let at = b.place(old, &unit).unwrap().host;
        assert!(b.find(&old, 0).is_some());
        b.cache.forget(None, only(5), EVERYWHERE);
        (0..2).for_each(|cpu| b.cache.quiet(cpu));
        let new = key(2, FAR);
        assert!(b.find(&new, 0).is_none(), "it falls asleep");
        (0..2).for_each(|cpu| b.cache.quiet(cpu));
        assert_eq!(b.find(&new, 0).unwrap().host, at);
        assert_eq!(b.cache.tally().taken_over, 1);
        for n in 0..count {
            let its = u64::from_le_bytes(read(at + u64::from(8 + 8 * n)));
            assert_eq!(its, FAR + u64::from(n % 16), "{n} of {count}");
        }
    }
}

#[test]
fn units_asleep_go_to_another_address_that_has_the_frame_once_nobody_is_in_them() {
    let pc_of = |found: Found| u64::from_le_bytes(read(found.host + 8));
    let with_pc = |word: u32| {
        let mut unit = piece(word, 8);
        unit.code.extend([0; 8]);
        unit.relocs = vec![Reloc::GuestPc { at: 8, add: 4 }];
        unit
    };
    // The program has ended, or has the page it leads to still.
    for ended in [true, false] {
        let b = bench();
        b.cache.quiet(0);
        // One page, of a frame that has another one elsewhere that is in use.
        let first = b.place(key(2, B), &with_pc(0)).unwrap();
        let second = b.place(key(2, B), &with_pc(2)).unwrap();
        let far = b.place(key(1, 3 * A), &piece(0, 0)).unwrap();
        let leaves = b.place(key(2, B), &piece(4, A as i64)).unwrap();
        for (exit, to) in [(first, second), (second, second), (leaves, far)] {
            assert!(b.cache.link(b.asked(exit), to));
        }
        let elsewhere = key(2, 5 * A);
        let used = b.place(elsewhere, &with_pc(6)).unwrap();
        let table = b.table();
        assert!(b.cache.enter(table, first));

        let new = key(2, A);
        assert_eq!(b.find(&new, 0), None, "in use");
        let known = b.origin(first.host + 3).unwrap();
        assert_eq!(b.still(&known), Some(known.pc));
        let before = b.cache.now();
        let moment = if ended {
            b.cache.forget(None, only(5), EVERYWHERE)
        } else {
            b.cache.unmark(Some(&only(5)), B..=B)
        };
        assert!(b.find(&elsewhere, 6).is_some());
        assert_eq!(b.find(&new, 0), None, "vCPU 0 may be in it");
        assert_eq!(b.still(&known), None);
        let known = b.origin(first.host + 3).unwrap();
        assert_eq!(b.still(&known), Some(known.pc));
        b.cache.quiet(0);
        assert!(b.cache.passed(moment));
        // What it is not for.
        b.cache.unmark(None, A..=A);
        let old = b.cache.find(0, &new, 0, before, all);
        assert_eq!(old, None, "an old walk");
        for other in [Key { ctx: EL1, ..new }, Key { frame: 3, ..new }] {
            assert_eq!(b.find(&other, 0), None, "{other:?}");
        }

        let found = b.find(&new, 0).unwrap();
        assert_eq!((found.host, found.pc), (first.host, A));
        assert_eq!(pc_of(found), A + 4, "its own address");
        assert_eq!(jump(found.host + 3), second.host, "of one page");
        assert_eq!(b.origin(found.host).unwrap().key, new);
        assert_eq!(b.still(&known), Some(known.pc - B + A));
        // From another address the same distance leads elsewhere.
        let exit = b.asked(b.find(&new, 4).unwrap());
        assert_eq!(b.follow(exit), Some((2 * A, None)));
        let tally = b.cache.tally();
        assert_eq!((tally.taken_over, tally.asleep), (1, ended.into()));
        // Nothing of it is left at the old one, by a table or by a walk, nor from before.
        assert_eq!(b.find(&key(2, B), 0), None);
        assert_eq!(b.cache.look_up(table, B), None);
        assert!(!b.cache.enter(table, first) && b.cache.key(first.unit).is_none());
        let there = b.find(&elsewhere, 6).unwrap();
        assert_eq!((pc_of(used), there.host), (5 * A + 4, used.host));

        // It is there as if it had been made there.
        let to_it = piece(0, A.wrapping_sub(6 * A).cast_signed());
        let own = b.place(key(7, 6 * A), &to_it).unwrap();
        assert!(b.cache.link(b.asked(own), b.find(&new, 0).unwrap()));
        b.cache.unmark(None, A..=A);
        b.asked(own);
        b.cache.quiet(0);
        // Asleep again, it goes back, and makes room as any page does.
        let back = b.find(&key(2, B), 0).unwrap();
        assert_eq!((back.host, pc_of(back)), (first.host, B + 4));
        b.cache.forget(None, only(5), EVERYWHERE);
        b.cache.make_room(&key(0, A), 0, BITE, &mut || false);
        assert_eq!(b.cache.tally().pages, 0);
        assert_eq!(b.find(&new, 0), None);
        assert_eq!(b.still(&known), None, "it is gone");
    }
}

/// The walk was too old, so the page changes hands and stays asleep.
#[test]
fn a_program_that_starts_and_ends_at_ever_other_addresses_has_few_copies() {
    // How many run at once.
    for many in 1..=4 {
        let (b, _) = marking();
        let place = |key| {
            b.cache
                .place(key, b.cache.now(), None, &image(&piece(0, 0)), &b.at)
        };
        for start in 0..100 {
            let its = |n: u64| (SpaceId::own(n as u16, 0), key(1, A + n * PAGE));
            let (space, key) = its(start);
            b.cache.go_to(0, space);
            let look = |pages: &mut [Asked]| {
                for page in pages {
                    page.found = (page.key == key).then_some(Mapping::PAGE);
                }
            };
            if b.cache.find(0, &key, 0, b.cache.now(), look).is_none() {
                place(key).unwrap();
                assert!(b.cache.find(0, &key, 0, b.cache.now(), look).is_some());
            }
            if let Some(ended) = start.checked_sub(many - 1) {
                b.cache.go_to(0, SpaceId(77));
                b.cache
                    .forget(None, its(ended).0..=its(ended).0, EVERYWHERE);
            }
            (0..3).for_each(|cpu| b.cache.quiet(cpu));
        }
        let pages = b.cache.tally().pages;
        assert!((many..=many + 2).contains(&pages), "{pages} for {many}");
    }
}

#[test]
fn what_a_vcpu_has_seen_of_runs_that_are_gone_does_not_pile_up() {
    const TABLE: u64 = 1 << 25;
    let (b, _) = marking_in(bench_of(1 << 16));
    let runs = b.cache.runs.clone().unwrap();
    for n in 1..=5000 {
        let key = key(n * PAGE, n * TABLE);
        b.place(key, &piece(0, 0)).unwrap();
        // One goes to another program and back meanwhile, whose TLBI takes the mark.
        assert!(b.cache.find(1, &key, 0, b.cache.now(), all).is_some());
        b.cache.go_to(1, SpaceId(6));
        b.cache.unmark(None, key.va_page..=key.va_page);
        b.change(key.frame);
        (0..3).for_each(|cpu| b.cache.quiet(cpu));
        if n % 100 == 0 {
            b.cache.go_to(1, SpaceId(5));
        }
        assert!(runs.records(0) <= 1024 && runs.records(1) <= 1024 + 1);
    }
}

std::thread_local! {
    /// How often a run, or what a vCPU has found, was looked at.
    pub(crate) static LOCKED: Cell<u64> = const { Cell::new(0) };
}

#[test]
fn nobody_waits_for_a_vcpu_that_walks_to_a_run_and_what_changes_meanwhile_counts() {
    /// Finds a page for a vCPU whose tables lead to all but some. `each`: what others do while it walks to a run's pages.
    fn find(b: &Bench, cpu: usize, key: &Key, not: &[Key], each: &dyn Fn()) -> Option<Found> {
        let look = |pages: &mut [Asked]| {
            // The page that is asked for itself is walked to with the lock.
            if pages.len() > 1 {
                assert!(b.cache.inner.try_lock().is_some(), "others wait for it");
                each();
            }
            for page in pages {
                let has = !not.contains(&page.key);
                page.found = has.then_some(Mapping {
                    global: true,
                    ..Mapping::PAGE
                });
            }
        };
        b.cache.find(cpu, key, 0, b.cache.now(), look)
    }
    /// The same page for vCPU 2, whose tables lead to all but others.
    fn parts(b: &Bench, keys: &[Key], not: &[Key]) {
        assert!(find(b, 2, &keys[0], not, &|| ()).is_some());
    }
    type Meanwhile = fn(&Bench, &[Key]);
    // The first one has all pages but the last two, and wants the first one, or the one that is asleep.
    let cases: [(Meanwhile, Option<[usize; 2]>); 5] = [
        (|_, _| {}, Some([5, 2])),
        // The same pages leave for somebody else, or one of them and another.
        (|b, keys| parts(b, keys, &keys[5..7]), Some([5, 2])),
        (|b, keys| parts(b, keys, &keys[4..6]), Some([4, 1])),
        // The page itself goes.
        (
            |b, keys| {
                b.cache.drop_frame(keys[0].frame);
                b.cache.drop_frame(keys[7].frame);
            },
            None,
        ),
        // All are to be walked to again.
        (
            |b, keys| {
                b.cache.unmark(None, keys[1].va_page..=keys[1].va_page);
            },
            Some([5, 2]),
        ),
    ];
    for (case, (meanwhile, left)) in cases.into_iter().enumerate() {
        for wants in [0, 7] {
            let (b, _) = marking_in(bench_of(1 << 16));
            b.cache.quiet(2);
            b.cache.go_to(2, SpaceId(5));
            let keys: Vec<Key> = (0..8).map(|n| key(1 + n, A + n * PAGE)).collect();
            let unit = image(&piece(0, 0));
            for (n, key) in keys.iter().enumerate() {
                let placed = b.cache.place(*key, b.cache.now(), None, &unit, &b.at);
                placed.unwrap();
                // Nobody has found the last one, so it is asleep.
                if n < 7 {
                    assert!(find(&b, 1, key, &[], &|| ()).is_some());
                }
            }
            let is_first = Cell::new(true);
            let each = || {
                if is_first.replace(false) {
                    meanwhile(&b, &keys);
                }
            };
            let found = find(&b, 0, &keys[wants], &keys[5..7], &each);
            assert!(!is_first.get(), "case {case}: it has not walked to a run");
            assert_eq!(found.is_some(), left.is_some(), "case {case}, {wants}");
            let Some([beside, apart]) = left.filter(|_| wants == 0) else {
                continue;
            };
            let inner = b.cache.inner.lock();
            let numbers: Vec<Option<u32>> = keys.iter().map(|key| inner.number(key)).collect();
            let of = |number| numbers.iter().filter(|&&other| other == number).count();
            assert_eq!([of(numbers[0]), of(numbers[6])], [beside, apart], "{case}");
            let runs = numbers.iter().flatten().collect::<BTreeSet<_>>();
            assert_eq!(inner.runs.as_ref().unwrap().how_many(), runs.len());
        }
    }
}

#[test]
fn the_links_between_a_page_and_others_are_cut_some_at_a_time_and_its_own_stay() {
    let (b, _) = marking();
    let to = b.place(key(1, A), &piece(0, 0)).unwrap();
    let own = b.place(key(1, A), &piece(8, 0)).unwrap();
    let mut exits = vec![b.asked(own)];
    for n in 0..3 {
        let at = B + n * PAGE;
        let from = b.place(key(2 + n, at), &piece(0, A.wrapping_sub(at) as i64));
        exits.push(b.asked(from.unwrap()));
    }
    for &exit in &exits {
        assert!(b.cache.link(exit, to));
    }
    let linked = || {
        let inner = b.cache.inner.lock();
        let mut links = inner.linked_to(to.unit.slot);
        core::iter::from_fn(|| inner.next_linked(&mut links)).count()
    };
    let thin = || b.cache.inner.lock().thin(&key(1, A), 2, false);
    assert_eq!(linked(), 4);
    assert!(thin(), "there is one more");
    assert_eq!(linked(), 2);
    assert!(!thin());
    assert_eq!(linked(), 1);
    assert_eq!(b.follow(exits[0]), Some((A, Some(to))));
}

/// A page that came first, and 3,000 units of another that lead to its unit, in room for 4,096.
fn one_that_all_call() -> (Bench, Found) {
    let b = bench_of(1 << 18);
    let to = b.place(key(1, A), &piece(0, 0)).unwrap();
    for n in 0..3000 {
        let page = B + n / 1000 * PAGE;
        let unit = piece(2 * (n % 1000) as u32, A.wrapping_sub(page) as i64);
        let from = b.place(key(2 + n / 1000, page), &unit).unwrap();
        assert!(b.cache.link(b.asked(from), to));
    }
    (b, to)
}

fn linked_to(b: &Bench, to: Found) -> usize {
    let inner = b.cache.inner.lock();
    let mut links = inner.linked_to(to.unit.slot);
    core::iter::from_fn(|| inner.next_linked(&mut links)).count()
}

#[test]
fn others_have_their_turn_while_a_page_that_thousands_lead_to_goes() {
    // As the oldest, and as it lies in the way of more bytes in one piece than are free.
    for len in [0, 100 << 10] {
        let (b, to) = one_that_all_call();
        let (mut before, mut turns) = (None, 0);
        let is_called = &mut || {
            // It is gone behind the last.
            if b.cache.inner.lock().pages.contains_key(&key(1, A)) {
                let now = linked_to(&b, to);
                assert!(before.is_none_or(|before| now + LINKS_AT_ONCE >= before));
                (before, turns) = (Some(now), turns + 1);
            }
            false
        };
        b.cache.make_room(&key(0, A), len, 0, is_called);
        assert_eq!(b.find(&key(1, A), 0), None);
        assert!(turns > 50, "{turns} turns for {len} bytes");
    }
}

#[test]
fn whoever_is_called_while_it_clears_a_piece_stops() {
    let (b, to) = one_that_all_call();
    b.cache.make_room(&key(0, A), 100 << 10, 0, &mut || true);
    let left = linked_to(&b, to);
    assert!((1..3000).contains(&left), "{left} links are left");
    // It is not kept from having it later.
    b.cache.make_room(&key(0, A), 100 << 10, 1, &mut || false);
    assert!(b.cache.spaces[0].is_held(100 << 10, &key(0, A)));
}

/// Eight pages of one run, which vCPUs 0 and 1 have found. The first of the last three has left it, and the run that it is in now.
fn parting(b: &Bench) -> (Vec<Key>, [u32; 2], Parting) {
    let keys: Vec<Key> = (0..8).map(|n| key(1 + n, A + n * PAGE)).collect();
    for key in &keys {
        b.place(*key, &piece(0, 0)).unwrap();
    }
    for cpu in [0, 1] {
        assert!(b.cache.find(cpu, &keys[0], 0, b.cache.now(), all).is_some());
    }
    let mut inner = b.cache.inner.lock();
    let from = inner.number(&keys[0]).unwrap();
    assert!(keys.iter().all(|key| inner.number(key) == Some(from)));
    let runs = b.cache.runs.as_ref().unwrap();
    let parting = split(runs, from, keys[5..].to_vec()).unwrap();
    let parting = b.cache.part_on(&mut inner, parting, &mut Looks(all));
    let to = inner.number(&keys[7]).unwrap();
    assert!(to != from && inner.number(&keys[6]) == Some(from));
    (keys, [from, to], parting.unwrap())
}

/// As [`Cache::find`] has the others leave, or only the next one.
fn part_on(b: &Bench, parting: Parting, has_all: bool) {
    let mut inner = b.cache.inner.lock();
    let mut parting = b.cache.part_on(&mut inner, parting, &mut Looks(all));
    while let Some(others) = parting.filter(|_| has_all) {
        parting = b.cache.part_on(&mut inner, others, &mut Looks(all));
    }
}

#[test]
fn whoever_had_the_mark_has_that_of_pages_that_left_one_by_one() {
    let (b, _) = marking_in(bench_of(1 << 16));
    let (keys, [from, to], others) = parting(&b);
    part_on(&b, others, true);
    let numbers = |keys: &[Key]| {
        let inner = b.cache.inner.lock();
        let numbers = keys.iter().filter_map(|key| inner.number(key));
        numbers.collect::<BTreeSet<_>>()
    };
    assert_eq!(numbers(&keys[..5]), [from].into());
    assert_eq!(numbers(&keys[5..]), [to].into());
    for cpu in [0, 1] {
        assert!([from, to].iter().all(|&run| b.cache.may(cpu)(Some(run))));
    }
    assert_eq!(b.cache.tally().split, [1, 3]);
}

/// The links to a page that is to leave go to its gate before, some at a time, and whoever has the lock in between may make a straight one.
#[test]
fn a_page_that_leaves_its_run_has_its_links_go_by_its_gate() {
    let (b, _) = marking_in(bench_of(1 << 16));
    let (keys, [_, to], mut others) = parting(&b);
    // From a page that stays, one that leaves, and one that has left. The last one is of another run now.
    let from = [0, 5, 7].map(|n| {
        let away = keys[6].va_page.wrapping_sub(keys[n].va_page) as i64;
        b.place(keys[n], &piece(8, away)).unwrap()
    });
    let back = b.place(keys[6], &piece(8, -6 * PAGE as i64)).unwrap();
    let (there, first) = (b.find(&keys[6], 0).unwrap(), b.find(&keys[0], 0).unwrap());
    b.cache.quiet(0);
    b.cache.quiet(1);
    b.cache.quiet(2);
    let exits = from.map(|from| b.asked(from));
    let is_straight = || from.map(|from| jump(from.host + 3) == there.host);
    let own = b.asked(back);
    let link = || exits.map(|exit| assert!(b.cache.link(exit, there)));
    link();
    assert!(b.cache.link(own, first));
    assert_eq!(is_straight(), [true, true, false]);
    assert_eq!(jump(back.host + 3), first.host);
    let next = others.next(b.cache.runs.as_ref().unwrap()).unwrap();
    assert_eq!(next, keys[6]);
    let thin = |most| {
        let mut inner = b.cache.inner.lock();
        inner.thin(&next, most, true)
    };
    assert!(thin(1) && !thin(1));
    assert_eq!(is_straight(), [false; 3]);
    link();
    let by_gate = jump(from[2].host + 3);

    part_on(&b, others, true);
    // Nobody has to ask for where they lead.
    let leads = |exit| {
        let (level, exit) = b.cache.place_of(exit).unwrap();
        b.cache.inner.lock().link_of(level, exit).is_some()
    };
    assert!(exits.into_iter().chain([own]).all(leads));
    assert_eq!(from.map(|from| jump(from.host + 3)), [by_gate; 3]);
    assert_ne!(jump(back.host + 3), first.host);
    assert_eq!(gate(by_gate).2, Some(to));
    // Once nobody can be there who has not found all, those that left together need no gate.
    for cpu in 0..3 {
        b.cache.quiet(cpu);
    }
    b.place(key(20, FAR), &piece(0, 0)).unwrap();
    assert_eq!(is_straight(), [false, true, true]);
}

#[test]
fn pages_that_left_before_the_vcpu_was_called_need_no_gate_between_them_either() {
    let (b, _) = marking_in(bench_of(1 << 16));
    let (keys, [_, to], others) = parting(&b);
    // From the one that has left to the one that is next.
    let from = b.place(keys[7], &piece(8, -PAGE.cast_signed())).unwrap();
    let there = b.find(&keys[6], 0).unwrap();
    let exit = b.asked(from);
    assert!(b.cache.link(exit, there));
    {
        let mut inner = b.cache.inner.lock();
        let others = b
            .cache
            .part_on(&mut inner, others, &mut Looks(all))
            .unwrap();
        b.cache.part_later(&mut inner, others);
        let left = keys.iter().map(|key| inner.number(key) == Some(to));
        assert!(left.eq([false, false, false, false, false, false, true, true]));
    }
    assert_ne!(jump(from.host + 3), there.host);
    for cpu in 0..3 {
        b.cache.quiet(cpu);
    }
    b.place(key(20, FAR), &piece(0, 0)).unwrap();
    assert_eq!(jump(from.host + 3), there.host);
}

/// Whoever goes to a page by a lookup table finds the way that was there before the page came to another run, whichever entry it is.
#[test]
fn a_page_that_leaves_its_run_has_all_of_its_gates_ask_for_the_other_one() {
    let (b, _) = marking_in(bench_of(1 << 16));
    let (keys, [from, to], others) = parting(&b);
    let last = &keys[6];
    b.place(*last, &entered_anywhere(8..13)).unwrap();
    let table = b.table();
    let ways = [0, 8, 9, 10, 11, 12].map(|word| {
        let found = b.find(last, word).unwrap();
        assert!(b.cache.enter(table, found));
        let way = lookup(table, found.pc).host;
        assert_eq!(gate(way), (found.host, found.pc, Some(from)));
        (found, way)
    });
    part_on(&b, others, false);
    for (found, way) in ways {
        assert_eq!(lookup(table, found.pc).host, way);
        assert_eq!(gate(way), (found.host, found.pc, Some(to)));
    }
}

#[test]
fn a_page_that_follows_others_takes_the_mark_from_whoever_lost_that_of_its_run_meanwhile() {
    let (b, _) = marking_in(bench_of(1 << 16));
    let (keys, [from, to], others) = parting(&b);
    b.cache.unmark(None, keys[6].va_page..=keys[6].va_page);
    assert!([0, 1].iter().all(|&cpu| b.cache.may(cpu)(Some(to))));
    // One has the run again as it is now, so all but the page that has left.
    assert!(b.cache.find(0, &keys[0], 0, b.cache.now(), all).is_some());
    part_on(&b, others, false);
    assert_eq!(b.cache.inner.lock().number(&keys[6]), Some(to));
    let may = |run| [0, 1].map(|cpu| b.cache.may(cpu)(Some(run)));
    assert_eq!([may(from), may(to)], [[true, false]; 2]);
    let not_there = |pages: &mut [Asked]| {
        for page in pages {
            page.found = (page.key != keys[6]).then_some(Mapping::PAGE);
        }
    };
    let found = b.cache.find(1, &keys[6], 0, b.cache.now(), not_there);
    assert_eq!(found, None, "it has not found this page");
}

/// Whoever has the old run alone may be in a page as that leaves, and has no mark by which a `TLBI` could tell.
#[test]
fn a_page_that_follows_others_is_left_only_once_whoever_has_the_old_run_alone_was_quiet() {
    let (b, _) = marking_in(bench_of(1 << 16));
    let (keys, [from, to], others) = parting(&b);
    b.cache.unmark(None, keys[7].va_page..=keys[7].va_page);
    for cpu in [0, 1] {
        b.cache.quiet(cpu);
    }
    let may = |run| [0, 1].map(|cpu| b.cache.may(cpu)(Some(run)));
    assert_eq!([may(from), may(to)], [[true; 2], [false; 2]]);
    part_on(&b, others, false);
    let left = b.cache.unmark(None, keys[6].va_page..=keys[6].va_page);
    b.cache.quiet(0);
    (0..3).for_each(|cpu| b.cache.go_in(cpu));
    let behind = b.cache.who_is_behind(left).0;
    assert_eq!(behind, 1 << 1, "vCPU 1 may be there still");
    b.cache.quiet(1);
    assert!(b.cache.let_go(left));
}

#[test]
fn a_tlbi_for_whole_tables_costs_the_same_however_many_runs_all_programs_have_there() {
    const TABLE: u64 = 1 << 25;
    let mut costs = Vec::new();
    for tables in [100, 1000] {
        let (b, marks) = marking_in(bench_of(1 << 20));
        // A run at each table. The first one's page is beside the range, but in a table with some of it.
        let page = |n: u64| key(1 + n, (1 + n) * TABLE + 8 * PAGE);
        let walk = |pages: &mut [Asked]| {
            for page in pages {
                page.found = Some(Mapping {
                    global: true,
                    ..Mapping::PAGE
                });
            }
        };
        let find = |cpu, n| {
            let found = b.cache.find(cpu, &page(n), 0, b.cache.now(), walk);
            assert!(found.is_some());
        };
        let unit = image(&piece(0, 0));
        for n in 0..tables {
            // Nobody has found it yet.
            let placed = b.cache.place(page(n), b.cache.now(), None, &unit, &b.at);
            placed.unwrap();
            find(0, n);
        }
        find(1, tables / 2);
        let has = |cpu: usize| {
            let marks = marks[cpu].iter();
            marks
                .filter(|mark| mark.load(Ordering::SeqCst) != 0)
                .count() as u64
        };
        assert_eq!([has(0), has(1)], [tables, 1]);
        (0..3).for_each(|cpu| b.cache.quiet(cpu));
        let before = LOCKED.get();
        // It is for an ASID that nobody has.
        let range = page(0).va_page + PAGE..=page(tables - 1).va_page;
        let moment = b.cache.unmark(Some(&SpaceId::all_of(9)), range.clone());
        costs.push(LOCKED.get() - before);
        assert_eq!([has(0), has(1)], [0, 0]);
        assert!(!b.let_go(moment), "somebody may be there");
        (0..3).for_each(|cpu| b.cache.quiet(cpu));
        assert!(b.let_go(moment));
        find(1, tables / 2);
        assert_eq!([has(0), has(1)], [0, 1]);
        // Another TLBI has just taken that mark. Whoever does the next one waits for the vCPU as well.
        let one = page(tables / 2).va_page;
        let first = b.cache.unmark(None, one..=one);
        let second = b.cache.unmark(Some(&SpaceId::all_of(9)), range);
        assert_eq!(has(1), 0);
        [0, 2].into_iter().for_each(|cpu| b.cache.quiet(cpu));
        assert!(!b.let_go(first) && !b.let_go(second));
        b.cache.quiet(1);
        assert!(b.let_go(second));
    }
    assert!(costs[0] == costs[1] && costs[0] < 30, "{costs:?}");
}

#[test]
fn a_program_costs_the_same_however_many_have_ended() {
    // All run the same page of code, or each has one of its own at the same address.
    for (programs, own) in [(10_000, false), (1000, true)] {
        let (b, _) = marking_in(bench_of(1 << 24));
        let costs = |run: &mut dyn FnMut()| {
            let before = LOCKED.get();
            run();
            LOCKED.get() - before
        };
        let mut starts = Vec::new();
        for n in 0..programs {
            let (cpu, space) = (n as usize % 2, SpaceId::own(n as u16, 0));
            let key = key(if own { 1 + n } else { 1 }, A);
            starts.push(costs(&mut || {
                b.cache.go_to(cpu, space);
                let look = |pages: &mut [Asked]| {
                    for page in pages {
                        page.found = (page.key == key).then_some(Mapping::PAGE);
                    }
                };
                let find = || b.cache.find(cpu, &key, 0, b.cache.now(), look);
                if find().is_none() {
                    b.cache
                        .place(key, b.cache.now(), None, &image(&piece(0, 0)), &b.at)
                        .unwrap();
                    assert!(find().is_some());
                }
                b.cache.go_to(cpu, SpaceId(5));
                let _: Moment = b.cache.forget(None, space..=space, EVERYWHERE);
                (0..3).for_each(|cpu| b.cache.quiet(cpu));
            }));
        }
        let most = starts.iter().max();
        assert!(most < Some(&500), "{most:?} for a program, own: {own}");
        let last: u64 = starts[starts.len() - 500..].iter().sum();
        assert!(last < 500 * 100, "{last} for the last 500, own: {own}");
        // The mark that all have had is taken.
        let taken = costs(&mut || {
            let _: Moment = b.cache.unmark(None, A..=A);
        });
        assert!(own || taken < 500, "{taken} for a TLBI");
    }
}

#[test]
fn a_tlbi_for_many_pages_of_a_run_has_all_of_it_looked_at_again() {
    let (b, marks) = marking_in(bench_of(1 << 16));
    let program = 1 << 32;
    let key = |n| key(n, program + n * PAGE);
    for n in 0..40 {
        let unit = image(&piece(0, 0));
        b.cache
            .place(key(n), b.cache.now(), None, &unit, &b.at)
            .unwrap();
    }
    let walked = |n| {
        let mut walked = Vec::new();
        let found = b.cache.find(0, &key(n), 0, b.cache.now(), |pages| {
            for page in pages {
                page.found = Some(Mapping::PAGE);
                walked.push(page.key);
            }
        });
        assert!(found.is_some());
        walked.sort_unstable();
        walked
    };
    for n in 0..40 {
        assert_eq!(walked(n), [key(n)]);
    }
    // How many pages it is for, and how many the vCPU then walks to.
    for (named, walks) in [(1, 1), (16, 16), (17, 40), (40, 40), (3, 3)] {
        let last = program + named * PAGE - 1;
        let gone = b.cache.unmark(None, program..=last);
        assert!(gone > Moment::PAST);
        assert_eq!(marks[0][0].load(Ordering::SeqCst), 0);
        assert_eq!(walked(0), (0..walks).map(key).collect::<Vec<_>>());
        assert_eq!(walked(39), []);
    }
}

#[test]
fn a_run_has_no_more_pages_than_a_vcpu_looks_at_in_one_go() {
    let (b, _) = marking_in(bench_of(1 << 18));
    let program = 1 << 32;
    for n in 0..2100 {
        let key = key(n, program + n * PAGE / 4);
        let unit = image(&piece(0, 0));
        b.cache
            .place(key, b.cache.now(), None, &unit, &b.at)
            .unwrap();
        let mut most = 0;
        let found = b.cache.find(0, &key, 0, b.cache.now(), |pages| {
            most = most.max(pages.len());
            (pages.iter_mut()).for_each(|page| page.found = Some(Mapping::PAGE));
        });
        assert!(found.is_some() && most <= 1024, "{most}");
    }
    let number = |n| b.cache.inner.lock().number(&key(n, program + n * PAGE / 4));
    assert_eq!(
        [0, 1023, 1024, 2047, 2048].map(number),
        [Some(0), Some(0), Some(1), Some(1), Some(2)]
    );
}

#[test]
fn all_of_the_kernels_code_is_one_run_and_a_tlbi_for_any_of_it_is_heard() {
    let (b, marks) = marking_in(bench_of(1 << 18));
    // Each at the addresses of another table.
    let key = |n| Key {
        frame: n,
        va_page: u64::MAX << 47 | n << 26,
        ctx: EL1,
    };
    let walked = |page: Key| {
        let (mut walked, mut most) = (0, 0);
        let found = b.cache.find(0, &page, 0, b.cache.now(), |pages| {
            (walked, most) = (walked + pages.len(), most.max(pages.len()));
            (pages.iter_mut()).for_each(|page| page.found = Some(Mapping::PAGE));
        });
        assert!(found.is_some() && most <= 1024, "{most}");
        walked
    };
    for n in 0..2100 {
        let unit = image(&piece(0, 0));
        let placed = b.cache.place(key(n), b.cache.now(), None, &unit, &b.at);
        placed.unwrap();
        walked(key(n));
        assert_eq!(b.cache.inner.lock().number(&key(n)), Some(0));
    }
    let has = || marks[0][0].load(Ordering::SeqCst) == 1;
    let at = |n: u64| key(n).va_page;
    let program = SpaceId::own(5, 0)..=SpaceId::own(5, u8::MAX);
    // The addresses, and how many pages the vCPU looks at again.
    for (va, walks) in [
        (at(7)..=at(7), 1),
        (at(7)..=at(9), 3),
        (at(7)..=at(107), 2100),
        (at(0) - (1 << 30)..=at(2099), 2100),
        (at(1) + PAGE..=at(2) - 1, 0),
        (at(2099) + PAGE..=u64::MAX, 0),
        (0..=1 << 47, 0),
    ] {
        assert!(has());
        b.cache.unmark(Some(&program), va.clone());
        assert_eq!(has(), walks == 0, "{va:#x?}");
        // One more, if that was not named.
        let again = walked(key(8));
        assert!([walks, walks + 1].contains(&again), "{va:#x?}: {again}");
    }
    b.cache.forget(Some(0), program, 0..=u64::MAX);
    assert!(has(), "that is for a program");
    b.cache.forget(
        Some(0),
        SpaceId::GLOBAL..=SpaceId::GLOBAL,
        1 << 63..=u64::MAX,
    );
    assert!(!has());
    assert_eq!(walked(key(8)), 2100);
    b.cache
        .forget(Some(0), SpaceId::GLOBAL..=SpaceId::GLOBAL, at(50)..=at(51));
    assert!(!has(), "a part of it is enough");
}

#[test]
fn a_page_that_was_taken_over_for_nothing_makes_room() {
    let b = bench();
    b.place(key(2, B), &piece(0, 0)).unwrap();
    b.cache.unmark(None, B..=B);
    let since = b.cache.now();
    b.cache.unmark(None, A..=A);
    assert_eq!(b.cache.find(0, &key(2, A), 0, since, all), None);
    assert!(b.cache.tally().taken_over == 1 && b.cache.tally().asleep == 1);
    b.cache.make_room(&key(0, A), 0, 0, &mut || false);
    assert_eq!(b.cache.tally().pages, 0);
}

#[test]
fn a_large_unit_with_its_address_far_inside_moves_too() {
    let b = bench_of(1 << 18);
    let mut unit = piece(0, 0);
    unit.code.resize((1 << 16) + 8, 0x90);
    unit.relocs = vec![Reloc::GuestPc {
        at: 1 << 16,
        add: 0,
    }];
    b.place(key(2, B), &unit).unwrap();
    b.cache.unmark(None, B..=B);
    let moved = b.find(&key(2, A), 0).unwrap();
    // SAFETY: it is in the unit.
    let its = unsafe { ((moved.host + (1 << 16)) as *const u64).read_unaligned() };
    assert_eq!(its, A);
}

#[test]
fn an_exit_is_linked_without_a_walk_to_code_that_somebody_walked_to_and_nobody_dropped_since() {
    let b = bench();
    b.cache.quiet(0);
    let to_b = piece(0, (B - A) as i64 + 4);
    let start = b.place(key(1, A), &to_b).unwrap();
    let exit = b.asked(start);
    assert_eq!(b.follow(exit), Some((B + 4, None)), "nothing is there");
    let table = b.table();
    assert_eq!(b.follow_in(table, B + 4), None);
    let other = Key {
        ctx: Ctx::TBI,
        ..key(2, B)
    };
    b.place(other, &piece(1, 0)).unwrap();
    b.place(key(2, B), &piece(4, 0)).unwrap();
    assert_eq!(b.follow(exit), Some((B + 4, None)), "not that word");
    let end = b.place(key(3, B), &piece(1, 0)).unwrap();
    // Once with the lock and once without.
    for _ in 0..2 {
        assert_eq!(b.follow(exit), Some((B + 4, Some(end))));
        assert_eq!(b.follow_in(table, B + 4), Some(end));
    }
    assert_eq!(b.cache.look_up(table, B + 4), Some(end.host));
    assert_eq!(jump(start.host + 3), end.host);
    b.cache.drop_frame(3);
    assert_eq!(b.asked(start), exit);
    assert_eq!(b.follow(exit), Some((B + 4, None)), "it is asleep");
    assert_eq!(b.follow_in(table, B + 4), None);
}

/// A unit with a row of 8 bytes for each word, which is entered at the first.
fn rows_of_8(words: u32, exits: Vec<Exit>) -> Unit {
    let row = |word| Row {
        host: 8 * word,
        word,
        len: 1,
        flags: FlagsAt::Saved,
        map: MapId::PLAN,
        commit: 0,
        enter: false,
    };
    Unit {
        code: [0x90, 0x90, 0x90, JMP, 0, 0, 0, 0].repeat(words as usize),
        used: core::iter::once(0..words).collect(),
        entries: vec![EntryPoint { word: 0, host: 0 }],
        side: (0..words).map(row).collect(),
        exits,
        ..Unit::default()
    }
}

/// Two branches: words 2 and 5 are where one leads, 4 is where the other goes on, whose jump is an exit.
struct TwoBranches {
    b: Bench,
    words: Vec<u32>,
    unit: Unit,
}

impl TwoBranches {
    fn new() -> TwoBranches {
        let mut words = vec![0xd503_201f; 4096];
        words[..6].copy_from_slice(&[
            0xeb01_001f, // cmp x0, x1
            0x5400_0080, // b.eq to 5
            0x9100_0442, // add x2, x2, #1
            0xb402_0000, // cbz x0, to another page
            0xd65f_03c0, // ret
            0xd65f_03c0, // ret
        ]);
        let exit = Exit {
            host: 8 * 3 + 3,
            target: 4 * 0x1003,
            stays: false,
        };
        let b = bench();
        b.cache.quiet(0);
        TwoBranches {
            b,
            words,
            unit: rows_of_8(6, vec![exit]),
        }
    }

    fn place(&self, key: Key) -> Found {
        self.b.place(key, &self.unit).unwrap();
        self.b.find(&key, 0).unwrap()
    }

    /// Of `known`, those that aren't get stops.
    fn stop(&self, key: &Key, known: &Notes) -> bool {
        let [on, jumped] = &known.all_ways(&self.words);
        self.b
            .cache
            .stop_at_ways(key, &self.words, [on, jumped], &mut || ())
    }

    /// What is known by now of each branch, and whether that is more than before.
    fn ways(&self, key: &Key, known: &mut Notes) -> (bool, [(bool, bool); 2]) {
        let is_new = self.b.cache.ways(key, &self.words, known, &mut || ());
        let ways = [0, 1].map(|n| known.ways(n).unwrap());
        (is_new, ways.map(|ways| (ways.on, ways.jumped)))
    }

    fn come(&self, unit: Found, word: u64) -> bool {
        // SAFETY: this thread alone uses the cache, and hasn't been quiet since it found the unit.
        unsafe { self.b.cache.pass(unit.host + 8 * word) }
    }

    /// The words of a unit at which there is an `int3`. The others are what they were.
    fn stops(&self, unit: Found) -> Vec<u64> {
        let code = &self.b.cache.codes[0];
        let byte = |word: u64| code.byte((unit.host + 8 * word - code.run(0)) as u32);
        assert!((0..6).all(|word| matches!(byte(word), INT3 | 0x90)));
        (0..6).filter(|&word| byte(word) == INT3).collect()
    }
}

const INT3: u8 = x86::INT3;

#[test]
fn a_vcpu_between_a_stubs_call_and_its_jump_goes_on_though_the_call_is_stopped_at() {
    let mut two = TwoBranches::new();
    // Word 2, where a branch goes on, begins with the call.
    let unit = &mut two.unit;
    let stub = [unit::CALL_NEXT.as_slice(), &[0; 4], &[0x90; 6]].concat();
    unit.code.splice(16..24, stub);
    for row in &mut unit.side[3..] {
        row.host += 8;
    }
    unit.exits[0].host += 8;
    unit.relocs = vec![Reloc::Stub {
        at: 22,
        id: Stub::Svc,
    }];
    let page = key(1, A);
    let placed = two.b.place(page, &two.unit).unwrap();
    let cache = &two.b.cache;
    cache.stop_at_jumps(placed.unit);
    two.stop(&page, &Notes::new(&two.words));
    let there = |at| u8::from_le_bytes(read(placed.host + at));
    assert_eq!([16, 21].map(there), [INT3; 2]);
    // SAFETY: this thread alone uses the cache, and hasn't been quiet since it placed the unit.
    let pass_jump = |at| unsafe { cache.pass_jump(placed.host + at) };
    assert!(pass_jump(21));
    assert!(!pass_jump(16), "that is the other kind");
    // SAFETY: the same.
    assert!(unsafe { cache.pass(placed.host + 16) });
    assert_eq!([16, 21].map(there), [CALL, JMP]);
}

#[test]
fn a_stop_behind_bytes_that_look_like_a_stubs_call_is_no_jump() {
    let mut two = TwoBranches::new();
    // `mov qword ptr [rbp - 24], 0`, and the same for the next place, where a branch goes on.
    let stores = [0x48, 0xc7, 0x45, 0xe8, 0, 0, 0, 0, 0x48, 0xc7, 0x45, 0xf0];
    two.unit.code[8..][..stores.len()].copy_from_slice(&stores);
    let page = key(1, A);
    let placed = two.place(page);
    two.stop(&page, &Notes::new(&two.words));
    let there = |at| u8::from_le_bytes(read(placed.host + at));
    assert_eq!([15, 16].map(there), [0, INT3]);
    let cache = &two.b.cache;
    // SAFETY: this thread alone uses the cache, and hasn't been quiet since it placed the unit.
    assert!(!unsafe { cache.pass_jump(placed.host + 16) });
    assert!(two.come(placed, 2));
    assert_eq!(there(16), 0x48);
}

#[test]
fn a_page_says_which_ways_its_branches_took() {
    let two = TwoBranches::new();
    let (b, page, mut known) = (&two.b, key(1, A), Notes::new(&two.words));
    let none = (false, false);
    let unit = two.place(page);
    assert_eq!(two.ways(&page, &mut known), (false, [none; 2]));
    two.stop(&page, &known);
    assert_eq!((two.stops(unit), b.cache.stops()), (vec![2, 4, 5], 3));
    assert_eq!(
        two.ways(&page, &mut known),
        (false, [none; 2]),
        "it may never have run"
    );
    assert!(two.come(unit, 2));
    assert!(two.come(unit, 2), "another vCPU had the old byte at hand");
    assert_eq!(two.stops(unit), [4, 5]);
    assert_eq!(two.ways(&page, &mut known), (true, [(true, false), none]));
    // That it was linked beforehand says nothing.
    b.place(key(2, A + 0x4000), &piece(3, 0)).unwrap();
    b.cache.link_page(&page);
    assert!(two.come(unit, 4));
    assert_eq!(two.ways(&page, &mut known), (false, [(true, false), none]));
    b.cache.drop_frame(2);
    let to = b.place(key(3, A + 0x4000), &piece(3, 0)).unwrap();
    let host = unit.host + 8 * 3;
    assert!(b.cache.link(b.asked(Found { host, ..unit }), to));
    assert!(two.come(unit, 5));
    assert_eq!(two.ways(&page, &mut known), (true, [(true, true); 2]));

    let next = |key: &Key| b.cache.next_page(Some(key));
    let all: Vec<Key> = core::iter::successors(b.cache.next_page(None), next).collect();
    let there = [key(1, A), key(2, A + 0x4000), key(3, A + 0x4000)];
    assert_eq!(all, there);
}

/// A machine that is busy or soon off gets no further than a third each time, and each of its starts has the same pages in the same order.
#[test]
fn turns_that_never_end_come_to_all_pages_by_and_by() {
    let b = bench();
    let pages: Vec<Key> = (1..=60).map(|n| key(n, A + 0x4000 * n)).collect();
    for page in &pages {
        b.place(*page, &piece(3, 0)).unwrap();
    }
    let (mut left, mut number) = (pages.clone(), 0x9e37_79b9_7f4a_7c15_u64);
    let mut starts = 0;
    while !left.is_empty() {
        let mut turn = Round::new();
        for _ in 0..pages.len() / 3 {
            number ^= number << 13;
            number ^= number >> 7;
            number ^= number << 17;
            let page = b.cache.next_in_turn(&mut turn, number).unwrap();
            left.retain(|its| *its != page);
        }
        starts += 1;
        assert!(starts < 40, "{left:?} never had their turn");
    }
    // One that ends has each page once, and then another one begins.
    let mut turn = Round::new();
    for number in [0, 7, 59, u64::MAX] {
        let next = || b.cache.next_in_turn(&mut turn, number);
        let mut all: Vec<Key> = core::iter::from_fn(next).collect();
        assert_eq!(all[0].frame, 1 + number % 60);
        all.sort_unstable();
        assert_eq!(all, pages);
    }
}

#[test]
fn a_page_of_which_nothing_is_new_has_its_turn_less_and_less_often() {
    let page = key(7, A);
    let mut rests = Rests::new();
    let mut looks = |is_new: bool, turns: usize| -> Vec<usize> {
        let mut all = Vec::new();
        for turn in 0..turns {
            if rests.is_due(&page) {
                rests.looked(&page, is_new);
                all.push(turn);
            }
            rests.next_turn();
        }
        all
    };
    assert_eq!(looks(true, 5), [0, 1, 2, 3, 4]);
    let quiet = looks(false, 80);
    let apart: Vec<usize> = quiet.windows(2).map(|two| two[1] - two[0]).collect();
    assert_eq!((quiet[0], apart[0]), (0, 1), "one time says little");
    assert!(apart.is_sorted() && apart.last() == Some(&8), "{quiet:?}");
    // It has news in its next one, and then has each again.
    assert_eq!(looks(true, 12).windows(2).last(), Some(&[10, 11][..]));
}

#[test]
fn pages_rest_each_by_itself() {
    let pages: Vec<Key> = (0..64).map(|number| key(number, A)).collect();
    let mut rests = Rests::new();
    let mut looks = vec![0; pages.len()];
    for _ in 0..40 {
        for (n, page) in pages.iter().enumerate() {
            if rests.is_due(page) {
                rests.looked(page, n % 4 == 0);
                looks[n] += 1;
            }
        }
        rests.next_turn();
    }
    // Two in a place would be seldom, and there are none among these.
    for (n, looks) in looks.into_iter().enumerate() {
        assert_eq!(looks == 40, n % 4 == 0, "page {n} had {looks} of 40 turns");
        assert!(
            looks == 40 || looks < 12,
            "page {n} had {looks} of 40 turns"
        );
    }
}

#[test]
fn ways_that_are_known_get_no_stop() {
    let two = TwoBranches::new();
    let (b, page, mut known) = (&two.b, key(1, A), Notes::new(&two.words));
    let unit = two.place(page);
    let ways = Ways {
        on: true,
        jumped: false,
    };
    assert!(known.went(0, ways));
    two.stop(&page, &known);
    assert_eq!(two.stops(unit), [4, 5]);
    assert_eq!(
        two.ways(&page, &mut known),
        (false, [(true, false), (false, false)])
    );
    assert!(two.come(unit, 5), "for the first time");
    assert_eq!(
        two.ways(&page, &mut known),
        (true, [(true, true), (false, false)])
    );
    b.cache.go_by(&page, &mut || ());
    let both = Ways {
        on: true,
        jumped: true,
    };
    assert!(known.went(1, both));
    assert!(!two.stop(&page, &known), "nothing is left to ask");
}

#[test]
fn a_vcpu_goes_on_from_a_stop_that_is_none_any_more() {
    let two = TwoBranches::new();
    let (b, page, known) = (&two.b, key(1, A), Notes::new(&two.words));
    let unit = two.place(page);
    two.stop(&page, &known);
    b.cache.go_by(&page, &mut || ());
    assert_eq!((two.stops(unit), b.cache.stops()), (vec![], 0));
    assert!(two.come(unit, 2));
    // The page's words change, so its unit goes, and nobody finds it any more. But the vCPU is there.
    two.stop(&page, &known);
    b.cache.drop_changed(|_, _, to| {
        to.fill(0);
        true
    });
    b.cache.go_by(&page, &mut || ());
    assert_eq!((two.stops(unit), b.cache.stops()), (vec![2, 4, 5], 3));
    assert!(two.come(unit, 2));
    assert_eq!(two.stops(unit), [4, 5]);
    b.cache.quiet(0);
    b.cache.free();
    assert_eq!(b.cache.stops(), 0, "its memory is another's");
    // SAFETY: no unit has the address, and nobody frees one here.
    assert!(!unsafe { b.cache.pass(unit.host + 0x1000) });
}

#[test]
fn a_vcpu_goes_where_others_went_while_somebody_has_the_lock() {
    let b = bench();
    b.cache.quiet(0);
    let target = (B - A) as i64;
    let [one, other] = [0, 2].map(|word| b.place(key(1, A), &piece(word, target)).unwrap());
    let to = b.place(key(2, B), &piece(0, 0)).unwrap();
    let table = b.table();
    let exit = b.asked(other);

    let held = b.cache.inner.lock();
    assert_eq!(b.follow(b.asked(one)), Some((B, Some(to))));
    assert_eq!(b.follow(exit), Some((B, Some(to))));
    assert_eq!(b.follow_in(table, B), Some(to));
    drop(held);
    assert_eq!((b.asked(other), b.cache.look_up(table, B)), (exit, None));

    assert_eq!(b.follow(exit), Some((B, Some(to))));
    assert_eq!(b.follow_in(table, B), Some(to));
    assert_eq!(jump(other.host + 3), to.host);
    assert_eq!(b.cache.look_up(table, B), Some(to.host));

    // Asleep, awake as another unit's page, and gone.
    b.cache.unmark(Some(&only(5)), B..=B);
    assert_eq!(b.follow(exit), Some((B, None)));
    assert!(!b.cache.link(exit, to), "found before the drop");
    let again = b.find(&key(2, B), 0).unwrap();
    assert_eq!(b.follow(exit), Some((B, Some(again))));
    b.change(2);
    assert_eq!(b.follow(exit), Some((B, None)));
    assert_eq!(b.follow_in(table, B), None);
}

#[test]
fn a_vcpu_finds_what_others_found_while_somebody_has_the_lock() {
    let (b, marks) = marking();
    let page = key(1, A);
    let there = b.place(page, &piece(0, 0)).unwrap();
    let held = b.cache.inner.lock();
    let find = |word, look| b.cache.find(1, &page, word, b.cache.now(), look);
    let astray: fn(&mut [Asked]) = |_| {};
    assert_eq!(find(0, astray), None, "its tables don't lead there");
    assert_eq!(marks[1][0].load(Ordering::SeqCst), 0);
    assert_eq!(find(0, all), Some(there));
    assert_eq!(find(0, |_| panic!("it has walked there")), Some(there));
    assert_eq!(find(1, all), None, "no such entry");
    drop(held);
}

#[test]
fn what_was_put_off_waits_for_its_own_times_alone() {
    let put_off = PutOff::new();
    // Of so many pages none has its place to itself.
    let others = || (1..=16 * PutOff::PLACES as u64).map(|n| n << 14);
    for _ in 0..2 * PutOff::MOST {
        let waits = others().filter(|&other| put_off.is_enough(other)).count();
        assert_eq!(waits, 0, "they waited for others' times");
    }
    let times = (0..).take_while(|_| !put_off.is_enough(7)).count();
    assert_eq!(times, PutOff::MOST as usize);
}

#[test]
fn a_vcpu_waits_for_the_lock_once_it_was_put_off_often_enough() {
    let b = bench();
    b.cache.quiet(0);
    let one = b.place(key(1, A), &piece(0, (B - A) as i64)).unwrap();
    let to = b.place(key(2, B), &piece(0, 0)).unwrap();
    let table = b.table();
    assert_eq!(b.follow_in(table, B), Some(to));
    let held = b.cache.inner.lock();
    (0..=PutOff::MOST).for_each(|_| assert_eq!(b.follow_in(table, B), Some(to)));
    drop(held);
    // Another takes its place in the table, or there was nothing to write.
    let other = b.place(key(3, B + (1 << 21)), &piece(0, 0)).unwrap();
    assert!(b.cache.enter(table, other));
    let exit = b.asked(one);
    let ways: [&(dyn Fn() + Sync); 4] = [
        &|| assert_eq!(b.follow(exit), Some((B, Some(to)))),
        &|| assert_eq!(b.follow_in(table, B), Some(to)),
        &|| _ = b.cache.link(exit, to),
        &|| _ = b.cache.enter(table, to),
    ];
    for way in ways {
        let held = b.cache.inner.lock();
        (0..PutOff::MOST).for_each(|_| way());
        std::thread::scope(|scope| {
            let waits = scope.spawn(way);
            while b.cache.inner.waiting() == 0 {
                assert!(!waits.is_finished(), "it went on without the lock");
                std::thread::yield_now();
            }
            drop(held);
        });
    }
    assert_eq!(jump(one.host + 3), to.host);
}

#[test]
fn a_unit_linked_to_itself_can_be_dropped() {
    let b = bench();
    let unit = b.place(key(1, A), &piece(0, 0)).unwrap();
    assert!(b.cache.link(b.asked(unit), unit));
    assert_eq!(jump(unit.host + 3), unit.host);
    b.change(1);
    b.asked(unit);
}

#[test]
fn a_unit_that_goes_leaves_the_other_links_to_its_target() {
    // Of three callers one goes and another is linked elsewhere, in either order; then the target.
    for case in 0..12 {
        let (gone, moved, moves_first) = (case % 3, (case + 1 + case / 3 % 2) % 3, case < 6);
        let left = 3 - gone - moved;
        let b = bench();
        let to = b.place(key(9, B), &piece(0, 0)).unwrap();
        let other = b.place(key(8, B), &piece(0, 0)).unwrap();
        let callers = [0, 1, 2].map(|n| {
            let page = A - PAGE * n;
            let unit = piece(0, (B - page) as i64);
            b.place(key(n, page), &unit).unwrap()
        });
        let exits = callers.map(|caller| b.asked(caller));
        assert!(exits.iter().all(|&exit| b.cache.link(exit, to)));
        if moves_first {
            assert!(b.cache.link(exits[moved], other));
        }
        b.change(gone as u64);
        if !moves_first {
            assert!(b.cache.link(exits[moved], other));
        }
        assert_eq!(jump(callers[left].host + 3), to.host, "case {case}");
        b.change(9);
        assert_eq!(b.asked(callers[left]), exits[left], "case {case}");
        assert_eq!(jump(callers[moved].host + 3), other.host, "case {case}");
        b.change(8);
        assert_eq!(b.asked(callers[moved]), exits[moved], "case {case}");
    }
}

#[test]
fn a_unit_goes_from_all_of_its_entries() {
    let b = bench();
    b.cache.quiet(0);
    let mut unit = piece(4, 0);
    unit.entries.push(EntryPoint { word: 5, host: 3 });
    let table = b.table();
    let mut hosts = Vec::new();
    for _ in 0..2 {
        let first = b.place(key(1, A), &unit).unwrap();
        let second = b.find(&key(1, A), 5).unwrap();
        assert_eq!((second.unit, second.host), (first.unit, first.host + 3));
        assert!(b.cache.enter(table, first) && b.cache.enter(table, second));
        b.change(1);
        for found in [first, second] {
            assert!(!hits(table, found.pc));
            let word = (found.pc % PAGE / 4) as u32;
            assert_eq!(b.find(&key(1, A), word), None);
        }
        b.cache.quiet(0);
        assert!(b.cache.reclaim(&mut b.cache.inner.lock()));
        hosts.push(first.host);
    }
    assert_eq!(hosts[0], hosts[1], "its memory was given back once");
}

#[test]
fn links_stay_in_a_context() {
    let cases = [
        (EL0, EL0, true),
        (EL1, EL1, true),
        (EL0, EL1, false),
        (EL0, Ctx::FP_TRAPPED, false),
    ];
    for (ctx, to_ctx, allowed) in cases {
        let b = bench();
        let whose = Key { ctx, ..key(1, A) };
        let from = b.place(whose, &piece(0, (B - A) as i64)).unwrap();
        let whose = Key {
            ctx: to_ctx,
            ..key(2, B)
        };
        let to = b.place(whose, &piece(0, 0)).unwrap();
        assert_eq!(
            b.cache.link(b.asked(from), to),
            allowed,
            "{ctx:?} to {to_ctx:?}"
        );
    }
    let b = bench();
    let from = b.place(key(1, A), &piece(0, 4)).unwrap();
    let to = b.place(key(2, B), &piece(0, 0)).unwrap();
    assert!(!b.cache.link(b.asked(from), to), "the exit goes elsewhere");
}

/// A unit without exits that is entered at each of these words.
fn entered_anywhere(words: core::ops::Range<u32>) -> Unit {
    let mut unit = piece(0, 0);
    let row = unit.side[0];
    unit.code = vec![0x90; 3 * words.len()];
    unit.used = core::iter::once(words.clone()).collect();
    unit.exits.clear();
    let at = |word| (word, (word - words.start) * 3);
    let entry = |(word, host)| EntryPoint { word, host };
    unit.entries = words.clone().map(at).map(entry).collect();
    let side = |(word, host)| Row { word, host, ..row };
    unit.side = words.clone().map(at).map(side).collect();
    unit
}

#[test]
fn a_unit_has_gates_for_the_entries_that_somebody_came_to_and_they_go_with_it() {
    let (b, _) = marking();
    b.cache.away(1);
    let whose = key(1, B);
    let words = 0..5;
    let unit = entered_anywhere(words.clone());
    b.cache.quiet(0);
    b.place(whose, &unit).unwrap();
    let without = b.cache.tally().code[0];
    let table = b.table();
    // Two units with the same entries: each is entered by its own gates.
    let other = b.place(key(2, B), &unit).unwrap();
    let mut gates = BTreeSet::new();
    for _ in 0..2 {
        for word in words.clone().rev() {
            let found = b.find(&whose, word).unwrap();
            assert!(b.cache.enter(table, found));
            let way = lookup(table, found.pc).host;
            assert_eq!(gate(way), (found.host, found.pc, Some(0)));
            assert_eq!(b.origin(way), None);
            gates.insert(way);
        }
    }
    assert_eq!(gates.len(), 5);
    // The first entry's is in the unit's own memory, and the others are two to a line.
    assert_eq!(b.cache.tally().code[0], 2 * without + 2 * 64);
    b.change(1);
    b.cache.quiet(0);
    b.change(3);
    assert_eq!(b.cache.tally().code[0], without, "the other's");
    assert_eq!(other.pc, B);
}

#[test]
fn a_dropped_unit_leaves_the_table_and_the_others_stay() {
    let b = bench();
    let gone = b.place(key(1, A), &piece(3, 0)).unwrap();
    let stays = b.place(key(2, B), &piece(5, 0)).unwrap();
    let table = b.table();
    for found in [gone, stays] {
        let Found { pc, host, .. } = found;
        assert!(!hits(table, pc));
        assert!(b.cache.enter(table, found));
        assert_eq!(lookup(table, pc), Entry { pc, host });
    }
    let kernel = b.cache.table(EL1).unwrap();
    assert!(!b.cache.enter(kernel, stays), "another context's");
    b.cache.drop_frame(1);
    assert!(!hits(table, gone.pc));
    assert_eq!(lookup(table, stays.pc).host, stays.host);
    assert!(!b.cache.enter(table, gone));
}

#[test]
fn an_empty_entry_is_found_by_no_address() {
    let b = bench();
    let table = b.table();
    // Every entry, by aligned and other addresses, below and above the hole, inside it, and tagged.
    let bases = [0, A, 1 << 47, 1 << 63, 0xa5 << 56, 0xa5 << 56 | A, !255];
    let any = || bases.into_iter().flat_map(|base| base..=base + 255);
    assert!(!any().any(|pc| hits(table, pc)));
    for word in 0..16 {
        let found = b.place(key(1, A), &piece(word, 0)).unwrap();
        assert!(b.cache.enter(table, found) && hits(table, found.pc));
    }
    b.cache.drop_frame(1);
    assert!(!any().any(|pc| hits(table, pc)));
}

#[test]
fn an_entry_that_took_a_dropped_ones_place_stays() {
    let b = bench();
    let table = b.table();
    let old = b.place(key(1, A), &piece(0, 0)).unwrap();
    let new = b.place(key(2, B), &piece(0, 0)).unwrap();
    assert!(b.cache.enter(table, old) && b.cache.enter(table, new));
    b.cache.drop_frame(1);
    assert_eq!(
        lookup(table, new.pc),
        Entry {
            pc: new.pc,
            host: new.host
        }
    );
}

#[test]
fn each_drop_takes_what_it_names() {
    let keys = [
        key(1, A),
        key(1, B),
        key(2, A),
        key(3, A),
        key(4, 0u64.wrapping_sub(PAGE)),
    ];
    type Act = fn(&Cache) -> Moment;
    let cases: &[(&str, Act, [bool; 5], bool)] = &[
        (
            "frame",
            |c| c.drop_frame(1),
            [false, false, true, true, true],
            false,
        ),
        (
            "an address",
            |c| c.unmark(Some(&only(5)), A + 8..=A + 11),
            [false, true, false, false, true],
            true,
        ),
        (
            "the last page",
            |c| c.unmark(None, B + PAGE..=u64::MAX),
            [true, true, true, true, false],
            true,
        ),
        (
            "a space",
            |c| c.forget(None, only(6), EVERYWHERE),
            [false; 5],
            true,
        ),
        (
            "changed",
            |c| {
                c.drop_changed(|k, w, to| {
                    assert_eq!((w, to.len()), (0, 2));
                    to.copy_from_slice(&[7, if k.frame == 2 { 8 } else { 7 }]);
                    true
                })
            },
            [true, true, false, true, true],
            false,
        ),
    ];
    for (name, act, stay, sleep) in cases {
        let b = bench();
        for key in keys {
            b.place(key, &piece(0, 0)).unwrap();
        }
        let before = b.cache.now();
        act(&b.cache);
        let found = |since| keys.map(|key| b.cache.find(0, &key, 0, since, all).is_some());
        assert_eq!(found(before), *stay, "{name}");
        // Who walks the ARM tables only now gets the same frame, or another key.
        let again = if *sleep { [true; 5] } else { *stay };
        assert_eq!(found(b.cache.now()), again, "{name}, by a new walk");
    }
}

#[test]
fn a_vcpu_finds_in_a_table_what_translated_code_would() {
    type Act = fn(&Cache) -> Moment;
    let cases: &[(&str, Act, bool)] = &[
        ("its frame", |c| c.drop_frame(1), false),
        ("its mapping", |c| c.unmark(None, A..=A), false),
        ("its space", |c| c.forget(None, only(5), EVERYWHERE), false),
        ("its words", |c| c.drop_changed(|_, _, _| false), false),
        ("another frame", |c| c.drop_frame(2), true),
        ("another address", |c| c.unmark(None, B..=B), true),
    ];
    for (name, act, stays) in cases {
        let b = bench();
        let found = b.place(key(1, A), &piece(3, 0)).unwrap();
        let [own, other, el1] = [EL0, Ctx::TBI, EL1].map(|ctx| b.cache.table(ctx).unwrap());
        assert_eq!(b.cache.look_up(own, found.pc), None);
        assert!(b.cache.enter(own, found));
        assert_eq!(b.cache.look_up(own, found.pc), Some(found.host));
        assert_eq!(b.cache.look_up(other, found.pc), None);
        assert_eq!(b.cache.look_up(el1, found.pc), None);
        let kernel = Key {
            ctx: EL1,
            ..key(3, B)
        };
        let kernel = b.place(kernel, &piece(0, 0)).unwrap();
        assert!(b.cache.enter(el1, kernel));
        assert_eq!(b.cache.look_up(el1, kernel.pc), Some(kernel.host));
        for near in [1, 4, 64, 256, 1 << 47, 1 << 56] {
            assert_eq!(b.cache.look_up(own, found.pc + near), None, "{near} on");
        }
        act(&b.cache);
        // As every vCPU does after its `quiet`.
        let own = b.table();
        let still = b.cache.look_up(own, found.pc);
        assert_eq!(still, stays.then_some(found.host), "{name}");
    }
}

#[test]
fn units_end_in_front_of_a_breakpoint_and_nothing_leads_to_one_that_begins_there() {
    let b = bench();
    let at = |cpu, all: &[u64]| {
        let breakpoints = core::array::from_fn(|i| all.get(i).copied());
        b.cache.break_at(cpu, breakpoints);
    };
    let its = Key {
        ctx: Ctx::POINTS,
        ..key(1, A)
    };
    let (pc, others) = (A + 4 * 4, key(1, A));
    let table = b.cache.table(its.ctx).unwrap();
    b.place(others, &piece(3, 0)).unwrap();
    b.place(its, &piece(3, 0)).unwrap();
    let there = b.place(its, &piece(4, 0)).unwrap();
    let from = b.place(its, &piece(8, 16)).unwrap();
    assert!(b.cache.link(b.asked(from), there) && b.cache.enter(table, there));

    let since = b.cache.now();
    b.cache
        .break_at(1, [None, None, None, None, None, Some(pc)]);
    assert!([3, 4].iter().all(|&word| b.find(&its, word).is_none()));
    assert!(!hits(table, pc));
    let exit = b.asked(from);
    // One that was made before.
    let made = image(&piece(3, 0));
    let late = b.cache.place(its, since, None, &made, &b.at);
    assert_eq!(late, Err(PlaceError::Overtaken));
    let splits = |key| {
        let mut splits = Words::NONE;
        b.cache.breaks(key, &mut splits);
        (0..4096)
            .filter(|&word| splits.has(word))
            .collect::<Vec<_>>()
    };
    assert_eq!(splits(&its), [4]);
    // Whose breakpoint it isn't goes on from there.
    let there = b.place(its, &piece(4, 0)).unwrap();
    assert!(!b.cache.link(exit, there) && !b.cache.enter(table, there));
    assert_eq!(b.find(&its, 4), Some(there));
    assert!(b.find(&others, 3).is_some() && splits(&others).is_empty());

    // It is another vCPU's as well until both have others.
    at(0, &[pc, B]);
    at(1, &[A + 8 * 4]);
    assert_eq!(splits(&its), [4, 8]);
    at(0, &[]);
    assert_eq!(splits(&its), [8]);
    assert!(b.cache.enter(table, there) && hits(table, pc));
}

#[test]
fn a_translation_that_a_drop_overtook_is_refused() {
    type Act = fn(&Cache) -> Moment;
    let cases: &[(Act, bool)] = &[
        (|c| c.drop_frame(1), true),
        (|c| c.drop_frame(2), false),
        (|c| c.unmark(Some(&only(5)), A..=A), true),
        (|c| c.unmark(None, A + PAGE - 1..=A + PAGE), true),
        (|c| c.unmark(None, A + PAGE..=u64::MAX), false),
        (|c| c.forget(None, only(5), EVERYWHERE), true),
        (|c| c.drop_changed(same), true),
    ];
    for (at, (act, refused)) in cases.iter().enumerate() {
        let b = bench();
        let since = b.cache.now();
        // The page is copied here; then another vCPU changes it and finds nothing to drop.
        act(&b.cache);
        let placed = b
            .cache
            .place(key(1, A), since, None, &image(&piece(0, 0)), &b.at);
        assert_eq!(placed == Err(PlaceError::Overtaken), *refused, "case {at}");
        assert!(b.place(key(1, A), &piece(8, 0)).is_ok(), "case {at}, again");
    }
    let b = bench();
    let since = b.cache.now();
    // As for each line of a page that a kernel has brought in.
    for _ in 0..300 {
        b.cache.drop_frame(2);
    }
    let placed = b
        .cache
        .place(key(1, A), since, None, &image(&piece(0, 0)), &b.at);
    assert!(placed.is_ok(), "all of them of another page");
    let since = b.cache.now();
    for at in 0..300 {
        b.cache.drop_frame(2 + at % 2);
    }
    let placed = b
        .cache
        .place(key(1, A + PAGE), since, None, &image(&piece(0, 0)), &b.at);
    assert_eq!(placed, Err(PlaceError::Overtaken), "too long ago to know");
}

#[test]
fn memory_is_used_again_only_after_every_vcpu_was_quiet() {
    let b = bench();
    b.cache.quiet(0);
    let mut frames = 0;
    while b.place(key(frames, A), &piece(0, 0)).is_ok() {
        frames += 1;
    }
    assert_eq!(frames, CODE as u64 / 64);
    // The first one has left already, as the last came.
    assert!(b.find(&key(0, A), 0).is_none());
    let first = b.find(&key(1, A), 0).unwrap();
    let moment = b.cache.drop_frame(1);
    b.change(1);
    assert!(!b.cache.passed(moment));
    let placed = b.place(key(frames, A), &piece(0, 0));
    assert!(matches!(placed, Err(PlaceError::Full(_))));
    let (id, row) = b.cache.find_host(first.host + 4).unwrap();
    assert_eq!(b.cache.key(id), Some(key(1, A)));
    assert_eq!(row.word, 1, "a vCPU may still be in it");

    b.cache.quiet(0);
    assert!(b.cache.passed(moment));
    b.place(key(frames, A), &piece(2, 0)).unwrap();
    let next = b.place(key(frames + 1, A), &piece(2, 0)).unwrap();
    assert_eq!(next.host, first.host);
    assert_ne!(next.unit, first.unit);
    assert_eq!(b.cache.key(first.unit), None);
}

/// A page goes and comes again before every vCPU has been quiet. Its first record is another page's then, not still its own.
#[test]
fn a_page_that_comes_again_at_once_has_a_record_of_its_own() {
    let (b, _) = marking();
    let all_quiet = || (0..3).for_each(|cpu| b.cache.quiet(cpu));
    let (one, other) = (key(1, A), key(2, B));
    all_quiet();
    b.place(one, &piece(0, 0)).unwrap();
    b.change(1);
    let again = b.place(one, &piece(0, 0)).unwrap();
    all_quiet();
    let its = b.place(other, &piece(0, 0)).unwrap();
    let record = |key| b.cache.inner.lock().pages[key].code;
    assert_ne!(record(&one), record(&other));
    assert_eq!(
        (b.find(&one, 0), b.find(&other, 0)),
        (Some(again), Some(its))
    );
    b.change(1);
    all_quiet();
    assert_eq!((b.find(&one, 0), b.find(&other, 0)), (None, Some(its)));
    b.change(2);
    assert_eq!(b.find(&other, 0), None);
}

#[test]
fn the_pages_that_came_first_make_room() {
    let b = bench();
    b.cache.quiet(0);
    let kernel = Key {
        ctx: EL1,
        ..key(99, B)
    };
    b.place(kernel, &piece(0, 0)).unwrap();
    let since = b.cache.now();
    // The last unit is of the oldest page, which sleeps by then, as there is little room left, and wakes.
    let units = CODE as u64 / 64;
    let page = |frame| key(frame, A);
    let its_digest = |frame| PageDigest(frame + 1);
    for frame in 0..units - 1 {
        b.place(page(frame), &piece(0, 0)).unwrap();
        b.set_digest(&page(frame), its_digest(frame));
    }
    b.place(page(0), &piece(2, 0)).unwrap();
    let placed = b.place(page(units), &piece(0, 0));
    assert!(matches!(placed, Err(PlaceError::Full(_))), "there is room");

    let moment = b.cache.make_room(&key(0, A), 0, 3, &mut || false);
    let share = units / 8;
    let gone = |frame| b.find(&page(frame), 0).is_none();
    let expected = |frame| (1..=share).contains(&frame);
    assert!((0..units - 1).all(|frame| gone(frame) == expected(frame)));
    assert!(b.find(&kernel, 0).is_some());

    assert!(!b.cache.passed(moment));
    assert_eq!(
        b.cache.make_room(&key(0, A), 0, 3, &mut || false),
        moment,
        "what waits is room enough"
    );
    assert!(!gone(share + 1));
    b.cache.quiet(0);
    assert!(b.cache.passed(moment));
    for frame in units..units + share {
        // Nothing the units are made from has changed, so what was copied before is still good.
        let placed = b
            .cache
            .place(page(frame), since, None, &image(&piece(0, 0)), &b.at);
        assert!(placed.is_ok(), "{frame}: {placed:?}");
    }

    let there = || (0..units + share).filter(|&frame| !gone(frame)).count();
    let before = there();
    b.cache.make_room(&kernel, 0, 0, &mut || false);
    assert!(b.find(&kernel, 0).is_none());
    assert_eq!(there(), before, "EL0's stay when EL1 needs room");

    let digest = |frame: u64| b.cache.digest(&page(frame));
    assert!((0..units - 1).all(|frame| digest(frame) == Some(its_digest(frame))));
    // Whoever makes a unit asks this each time, and is to have the lock for it only where a program did write.
    let is_known = |frame: u64| b.cache.not_written.has(page(frame).frame);
    assert!((0..units - 1).all(is_known));
    b.change(1);
    assert_eq!((digest(0), digest(1)), (Some(its_digest(0)), None));
    assert_eq!(digest(2), Some(its_digest(2)));
    b.cache.drop_changed(same);
    // The first page is still there.
    assert_eq!((digest(0), digest(2)), (Some(its_digest(0)), None));
}

#[test]
fn one_vcpu_without_work_makes_room_and_waits_for_no_lock_that_stands_still() {
    let b = bench();
    let cache = &b.cache;
    cache.is_short.store(true, Ordering::Relaxed);
    let held = cache.inner.lock();
    assert!(!cache.make_room_ahead());
    drop(held);
    // It is to do still, and somebody else may.
    assert!(cache.is_short.load(Ordering::Relaxed) && !cache.has_helper.load(Ordering::Relaxed));
    // No other beside the one that does it.
    cache.has_helper.store(true, Ordering::Relaxed);
    assert!(!cache.make_room_ahead() && cache.is_short.load(Ordering::Relaxed));
    cache.has_helper.store(false, Ordering::Relaxed);
    // The next has its turn: it finds that there is enough.
    assert!(!cache.make_room_ahead() && !cache.is_short.load(Ordering::Relaxed));
}

#[test]
fn pages_that_sleep_make_room_before_all_others() {
    let b = bench();
    let pages: Vec<Key> = (0..6).map(|n| key(n, A + n * PAGE)).collect();
    for &page in &pages {
        b.place(page, &piece(0, 0)).unwrap();
    }
    // The third falls asleep, the second does and wakes, the fifth falls asleep.
    for (n, wakes) in [(2, false), (1, true), (4, false)] {
        let va = pages[n].va_page;
        b.cache.unmark(None, va..=va);
        assert!(!wakes || b.find(&pages[n], 0).is_some());
    }
    let left = || {
        let inner = b.cache.inner.lock();
        let there = |page: &&Key| inner.pages.contains_key(page);
        pages.iter().filter(there).map(|page| page.frame).collect()
    };
    for (gone, rest) in [
        (2, vec![0, 1, 3, 4, 5]),
        (4, vec![0, 1, 3, 5]),
        (0, vec![1, 3, 5]),
        (3, vec![1, 5]),
        (5, vec![1]),
    ] {
        let oldest = b.cache.inner.lock().oldest(0..2, usize::MAX, |_| false);
        assert_eq!(oldest, Some(pages[gone]));
        b.cache
            .inner
            .lock()
            .cut(&pages[gone], None, false, None, &b.cache.moments);
        let now: Vec<u64> = left();
        assert_eq!(now, rest);
    }
}

#[test]
fn pages_that_nobody_has_found_make_room_before_older_ones_that_are_run() {
    let (b, _) = marking();
    let most = CODE as u64 / 64;
    // No page falls asleep by itself before the last eighth fills.
    let units = most / 8 * 6;
    // Two programs, one after the other. The second has ended.
    let page = |n| key(n, A + n * PAGE);
    for n in 0..units {
        let program = n / (units / 2);
        b.cache.go_to(0, SpaceId::own(program as u16, 0));
        let key = page(n);
        let unit = image(&piece(0, 0));
        b.cache
            .place(key, b.cache.now(), None, &unit, &b.at)
            .unwrap();
        let found = b.cache.find(0, &key, 0, b.cache.now(), |pages| {
            for page in pages {
                let is_own = page.key.frame / (units / 2) == program;
                page.found = is_own.then_some(Mapping::PAGE);
            }
        });
        assert!(found.is_some());
    }
    b.cache.go_to(0, SpaceId::own(0, 0));
    b.cache.forget(None, SpaceId::all_of(1), EVERYWHERE);
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    let slept = b.cache.tally().slept;
    b.cache.make_room(&key(0, A), 0, 3, &mut || false);
    let put_to_sleep = b.cache.tally().slept - slept;
    assert_eq!(put_to_sleep, 0, "the others are not looked at");
    let share = most / 8;
    let inner = b.cache.inner.lock();
    let is_there = |n| inner.pages.contains_key(&page(n));
    let gone: Vec<u64> = (0..units).filter(|&n| !is_there(n)).collect();
    assert_eq!(gone, (units / 2..units / 2 + share).collect::<Vec<_>>());
}

#[test]
fn a_page_that_another_vcpu_has_asked_for_makes_room_after_the_others() {
    let (b, _) = marking();
    let pages = [0, 1, 2].map(|n| key(n, A + n * PAGE));
    for page in pages {
        b.place(page, &piece(0, 0)).unwrap();
    }
    let oldest = || b.cache.inner.lock().oldest(0..2, usize::MAX, |_| false);
    assert_eq!(oldest(), Some(pages[0]));
    assert!(b.cache.find(1, &pages[0], 0, b.cache.now(), all).is_some());
    assert_eq!(oldest(), Some(pages[1]));
    assert_eq!(oldest(), Some(pages[1]), "nobody has come since");
}

#[test]
fn pages_fall_asleep_one_by_one_as_the_last_eighth_fills() {
    let b = bench();
    let units = CODE as u64 / 64;
    let mut before = 0;
    for frame in 0..units {
        b.place(key(frame, A + frame * PAGE), &piece(0, 0)).unwrap();
        let asleep = b.cache.tally().asleep;
        assert!(asleep <= before + 1, "{asleep} after {before}, {frame}");
        assert!(asleep == 0 || frame > units / 8 * 7, "{asleep}, {frame}");
        before = asleep;
    }
    // The last one had another make room for the next.
    assert_eq!(before, units / 8 - 2);
}

#[test]
fn a_page_with_many_links_falls_asleep_ahead_of_need_after_some_were_cut_at_a_time() {
    let b = bench_of(1 << 16);
    let units = (1 << 16) / 64;
    let to = b.place(key(0, A), &piece(0, 0)).unwrap();
    let left = || {
        let inner = b.cache.inner.lock();
        let mut links = inner.linked_to(to.unit.slot);
        let count = core::iter::from_fn(|| inner.next_linked(&mut links)).count();
        (count, inner.pages[&key(0, A)].asleep)
    };
    let mut before = (0, false);
    let mut most = 0;
    for n in 1..units {
        let at = A + n * PAGE;
        let from = b.place(key(n, at), &piece(0, A.wrapping_sub(at) as i64));
        let now = left();
        most = most.max(before.0 - now.0);
        // All before the last eighth fills.
        if n <= 300 {
            assert!(b.cache.link(b.asked(from.unwrap()), to));
        }
        before = left();
        if before.1 {
            break;
        }
    }
    assert_eq!(before, (0, true));
    assert!(
        (1..=TIRED * LINKS_AT_ONCE).contains(&most),
        "{most} at once"
    );
}

#[test]
fn whoever_places_finds_room_as_others_quiet_down_in_time() {
    let b = bench();
    let units = CODE as u64 / 64;
    // Three times as much as there is room for. Nobody ever asks for room.
    for frame in 0..3 * units {
        let key = key(frame, A + frame * PAGE);
        assert!(b.place(key, &piece(0, 0)).is_ok(), "{frame}");
        assert!(b.find(&key, 0).is_some());
        (0..3).for_each(|cpu| b.cache.quiet(cpu));
    }
    let tally = b.cache.tally();
    assert!(tally.pages > units / 64 * 62, "{} of {units}", tally.pages);
}

#[test]
fn who_has_nothing_to_do_leaves_a_32nd_of_the_room_free() {
    let b = bench();
    let units = CODE as u64 / 64;
    let fill = |frames: core::ops::Range<u64>| {
        for frame in frames {
            b.place(key(frame, A + frame * PAGE), &piece(0, 0)).unwrap();
        }
    };
    fill(0..units / 32 * 30);
    assert!(!b.cache.make_room_ahead(), "there is enough");
    fill(units / 32 * 30..units / 64 * 63);
    let before = b.cache.tally().pages;
    while b.cache.make_room_ahead() {}
    let after = b.cache.tally().pages;
    assert_eq!((before, after), (units / 64 * 63, units / 64 * 62));
    // It frees them as well, once all were quiet.
    (0..3).for_each(|cpu| b.cache.quiet(cpu));
    while b.cache.make_room_ahead() {}
    assert_eq!(b.cache.tally().code[0], after * 64);
}

/// Thousands may have waited for the same moment, and everybody else waits for the lock meanwhile.
#[test]
fn what_frees_nothing_goes_a_little_at_a_time_until_none_is_left() {
    let (b, _) = marking_in(bench_of(1 << 18));
    let pages: Vec<Key> = (1..=1000).map(|n| key(n, A + n * PAGE)).collect();
    let waits = || b.cache.inner.lock().retired.iter().count();
    let sleep = || {
        for page in &pages {
            assert!(b.find(page, 0).is_some());
        }
        let mut inner = b.cache.inner.lock();
        for &page in &pages {
            b.cache.put_to_sleep(&mut inner, page);
        }
        drop(inner);
        (0..2).for_each(|cpu| b.cache.quiet(cpu));
        assert!(waits() >= pages.len());
    };
    for &page in &pages {
        b.place(page, &piece(0, 0)).unwrap();
    }
    sleep();
    loop {
        let before = waits();
        let goes_on = b.cache.reclaim(&mut b.cache.inner.lock());
        assert!(before - waits() <= AT_ONCE);
        if !goes_on {
            break;
        }
    }
    assert_eq!(waits(), 0);
    // One call finds too much, and tells those who have nothing to do.
    sleep();
    assert!(b.cache.reclaim(&mut b.cache.inner.lock()));
    assert!(waits() > 0);
    while b.cache.make_room_ahead() {}
    assert_eq!(waits(), 0);
}

#[test]
fn a_page_with_many_units_goes_some_at_a_time() {
    let (b, _) = marking_in(bench_of(1 << 16));
    let count = 2 * AT_ONCE + 10;
    for n in 0..count as u32 {
        b.place(key(1, A), &piece(2 * n, 0)).unwrap();
    }
    b.cache
        .cut(&mut b.cache.inner.lock(), key(1, A), None, Why::Dropped);
    (0..2).for_each(|cpu| b.cache.quiet(cpu));
    let units = || b.cache.tally().units as usize;
    assert_eq!(units(), count);
    let mut goes_on = true;
    while goes_on {
        let before = units();
        goes_on = b.cache.reclaim(&mut b.cache.inner.lock());
        assert!(before - units() <= AT_ONCE);
    }
    assert_eq!((units(), b.cache.tally().code[0]), (0, 0));
}

/// The one piece of memory that it can have lies behind all that frees nothing.
#[test]
fn who_needs_room_behind_much_that_frees_none_asks_again_and_again() {
    let (b, _) = marking_in(bench_of(1 << 18));
    let pages: Vec<Key> = (1..=1000).map(|n| key(n, A + n * PAGE)).collect();
    for &page in &pages {
        b.place(page, &piece(0, 0)).unwrap();
    }
    let mut inner = b.cache.inner.lock();
    for &page in &pages[1..] {
        b.cache.put_to_sleep(&mut inner, page);
    }
    b.cache.cut(&mut inner, pages[0], None, Why::Dropped);
    drop(inner);
    let all = core::iter::from_fn(|| b.cache.spaces[0].take(64, None));
    let all: Vec<_> = all.collect();
    assert!(!all.is_empty());
    let waits = || b.cache.inner.lock().retired.iter().count();
    let new = key(2000, A + 2000 * PAGE);
    let place = || b.place(new, &piece(0, 0)).map(|_| ());
    assert!(
        matches!(place(), Err(PlaceError::Full(_))),
        "nobody was quiet"
    );
    (0..2).for_each(|cpu| b.cache.quiet(cpu));
    let mut times = 0;
    loop {
        let before = waits();
        let placed = place();
        assert!(before - waits() <= AT_ONCE);
        if placed.is_ok() {
            break;
        }
        assert_eq!(placed, Err(PlaceError::Later));
        times += 1;
    }
    assert!(times >= pages.len() / AT_ONCE);
}

#[test]
fn what_was_given_back_is_free_once_all_were_quiet() {
    let b = bench();
    b.cache.quiet(0);
    for frame in 0..8 {
        b.place(key(frame, A + frame * PAGE), &piece(0, 0)).unwrap();
    }
    b.cache.inner.lock().most_notes = PAGE_NOTES << BITE;
    let noted = || b.cache.inner.lock().notes;
    let before = noted();
    let moment = b.cache.give_back(&mut || false);
    assert_eq!(b.cache.tally().pages, 7);
    b.cache.free();
    assert!(b.cache.inner.lock().unfreed_notes > 0);
    b.cache.quiet(0);
    assert!(b.cache.passed(moment));
    b.cache.free();
    assert_eq!(b.cache.inner.lock().unfreed_notes, 0);
    assert!(noted() < before);
}

#[test]
fn what_is_noted_is_what_there_is() {
    let b = bench();
    b.cache.quiet(0);
    let is_right = || {
        let inner = b.cache.inner.lock();
        let pages = inner
            .pages
            .values()
            .map(|page| page.starts.bytes() + PAGE_NOTES);
        let units = 0..inner.placed.len() as u32;
        let units = units
            .filter(|&slot| inner.placed[slot].is_live())
            .map(|slot| inner.placed.of(slot).kept());
        assert_eq!(inner.notes, pages.sum::<usize>() + units.sum::<usize>());
        inner.free_notes()
    };
    let none = is_right();
    // One place is left free between any two of the units that stay.
    for word in 0..8 {
        for frame in 0..4 {
            b.place(key(frame, A + frame * PAGE), &piece(2 * word, 0))
                .unwrap();
        }
        is_right();
    }
    let drop = |frame| {
        b.cache.drop_frame(frame);
        b.cache.compare(frame, b.cache.now(), &[0; WORDS.len()]);
        b.cache.quiet(0);
        b.cache.free();
    };
    (1..3).for_each(drop);
    assert!(is_right() > 4 * none);
    [0, 3].into_iter().for_each(drop);
    assert_eq!((is_right(), b.cache.inner.lock().notes), (none, 0));
}

#[test]
fn a_page_that_sleeps_ahead_of_need_is_waited_for_by_whatever_changes_it_later() {
    type Change = fn(&Cache) -> Moment;
    let here = key(1, A);
    let cases: [(&str, Change); 5] = [
        ("by address", |c| c.unmark(Some(&only(5)), A..=A)),
        ("by ASID", |c| c.forget(None, only(5), EVERYWHERE)),
        ("everything", |c| c.unmark(None, EVERYWHERE)),
        ("ic", |c| c.drop_frame(1)),
        ("room", |c| c.make_room(&key(0, A), 0, BITE, &mut || false)),
    ];
    for (what, change) in cases {
        let (b, _) = marking();
        let unit = b.place(here, &piece(0, B as i64 - A as i64)).unwrap();
        let next = b.place(key(2, B), &piece(0, 0)).unwrap();
        assert!(b.cache.link(b.asked(unit), next));
        // vCPU 0 is in it, and it is the one awake for longest.
        b.cache.quiet(1);
        let mut inner = b.cache.inner.lock();
        let tired = [(); 2].map(|()| inner.awake_longest(0..1, LOOKS, |_| false));
        assert_eq!(tired, [Some(here); 2]);
        b.cache.put_to_sleep(&mut inner, here);
        drop(inner);
        assert_eq!(b.origin(unit.host).unwrap().key, here, "{what}");
        b.asked(unit);

        let moment = change(&b.cache);
        b.cache.quiet(1);
        assert!(!b.let_go(moment), "{what}: vCPU 0 is in it");
        assert_eq!(b.find(&key(1, 5 * A), 0), None, "{what}: it moves");
        b.cache.quiet(0);
        assert!(b.let_go(moment), "{what}");
    }
}

/// Goes to each of these pages in turn, and says how many had to be made.
fn go_round(b: &Bench, pages: core::ops::Range<u64>) -> usize {
    let is_new = |n: &u64| {
        let key = key(*n, A + n * PAGE);
        b.cache.quiet(0);
        if b.find(&key, 0).is_some() {
            return false;
        }
        let mut tries = 0;
        while let Err(error) = b.place(key, &piece(0, 0)) {
            assert!(matches!(error, PlaceError::Full(_)));
            b.cache.make_room(&key, 0, tries, &mut || false);
            b.cache.quiet(0);
            tries += 1;
        }
        true
    };
    pages.filter(is_new).count()
}

/// So many pages there is room for in the tests of who goes round.
const ROOM: u64 = 256;

#[test]
fn a_round_that_is_too_long_keeps_most_of_what_fits() {
    for (more, most) in [(8, 40), (ROOM / 2, ROOM / 2 + 40)] {
        let b = bench_of(ROOM as usize * 64);
        let made: Vec<_> = (0..12).map(|_| go_round(&b, 0..ROOM + more)).collect();
        std::println!("{more} too many: {made:?}");
        assert!(
            made[4..].iter().all(|&made| made as u64 <= most),
            "{made:?}"
        );
    }
}

/// The first is one of three that ran in turn, and the other is new.
#[test]
fn whoever_goes_on_with_one_program_soon_has_all_of_it() {
    const EACH: u64 = ROOM / 2;
    for (next, visits) in [(0, 6), (3, 1)] {
        let b = bench_of(ROOM as usize * 64);
        for _ in 0..6 {
            go_round(&b, 0..3 * EACH);
        }
        let pages = next * EACH..(next + 1) * EACH;
        let made: Vec<_> = (0..8).map(|_| go_round(&b, pages.clone())).collect();
        std::println!("program {next}: {made:?}");
        assert!(
            made[visits..].iter().all(|&made| made == 0),
            "program {next}: {made:?}"
        );
    }
}

/// Programs come and stay, each with pages that run once, as it starts, and all run the same libraries all the time. There is
/// room for the libraries and a few programs.
#[test]
fn what_runs_all_the_time_stays_when_room_is_made_for_what_ran_once() {
    const LIBRARIES: u64 = 16;
    const OWN: u64 = 8;
    const PROGRAMS: u64 = 60;
    let (b, _) = marking();
    let mut made = [0; 2];
    let mut run = |program: u64, n: u64| {
        let is_own = n >= LIBRARIES;
        let key = if is_own {
            key(1000 + program * OWN + n, 2 * A + n * PAGE)
        } else {
            key(n, A + n * PAGE)
        };
        let has = |inner: &Inner| {
            let runs = b.cache.runs.as_ref().unwrap();
            inner.number(&key).is_some_and(|number| runs.has(0, number))
        };
        // By a jump that asks nobody.
        if has(&b.cache.inner.lock()) {
            return;
        }
        let find = || {
            b.cache.find(0, &key, 0, b.cache.now(), |pages| {
                for page in pages {
                    let frame = page.key.frame;
                    let its = frame < 1000 || (frame - 1000 - LIBRARIES) / OWN == program;
                    page.found = its.then_some(Mapping::PAGE);
                }
            })
        };
        while find().is_none() {
            let unit = image(&piece(0, 0));
            let placed = b.cache.place(key, b.cache.now(), None, &unit, &b.at);
            match placed {
                Ok(_) => made[usize::from(is_own)] += 1,
                Err(_) => {
                    b.cache.make_room(&key, 0, 0, &mut || false);
                    (0..3).for_each(|cpu| b.cache.quiet(cpu));
                }
            }
        }
    };
    for program in 0..PROGRAMS {
        b.cache.go_to(0, SpaceId::own(program as u16, 0));
        for n in LIBRARIES..LIBRARIES + OWN {
            run(program, n);
            (0..LIBRARIES).for_each(|n| run(program, n));
        }
    }
    assert_eq!(made[1], PROGRAMS * OWN);
    assert!(made[0] < 2 * LIBRARIES, "{} times", made[0]);
}

#[test]
fn making_room_again_and_again_drops_everything() {
    let b = bench();
    for frame in 0..CODE as u64 / 64 {
        b.place(key(frame, A), &piece(0, 0)).unwrap();
    }
    for tries in 0..12 {
        b.cache.quiet(0);
        b.cache.make_room(&key(0, A), 0, tries, &mut || false);
        b.cache.quiet(0);
        // Whoever places a unit frees what was dropped before.
        while b.cache.inner.lock().unfreed[0] > 0 {
            assert!(b.cache.reclaim(&mut b.cache.inner.lock()));
        }
    }
    let mut whole = piece(0, 0);
    whole.code.resize(CODE - 64, 0x90);
    b.place(key(99, A), &whole).unwrap();
}

#[test]
fn a_page_has_a_digest_as_long_as_it_has_units() {
    let b = bench();
    let key = key(1, A);
    assert_eq!(b.cache.digest(&key), None);
    b.place(key, &piece(0, 0)).unwrap();
    assert_eq!(b.cache.digest(&key), None);
    b.cache
        .place(
            key,
            b.cache.now(),
            Some(PageDigest(1)),
            &Image::new(&piece(2, 0), &WORDS).unwrap(),
            &b.at,
        )
        .unwrap();
    assert_eq!(b.cache.digest(&key), Some(PageDigest(1)));
    b.place(key, &piece(4, 0)).unwrap();
    assert_eq!(b.cache.digest(&key), Some(PageDigest(1)));
    let elsewhere = Key { va_page: B, ..key };
    assert_eq!(
        b.cache.digest(&elsewhere),
        Some(PageDigest(1)),
        "the same frame"
    );
    let other = Key { frame: 2, ..key };
    assert_eq!(b.cache.digest(&other), None);
    b.cache.drop_frame(1);
    assert_eq!(b.cache.digest(&key), None, "it may have changed");
    b.cache.compare(1, b.cache.now(), &WORDS);
    assert!(b.find(&key, 0).is_some());
    assert_eq!(b.cache.digest(&key), None, "where it has no units");
}

#[test]
fn units_of_the_same_bytes_stay_when_their_frame_is_said_to_change() {
    let b = bench();
    b.cache.quiet(0);
    let [here, there] = [key(1, A), key(1, B)];
    // Of words 0 and 1, and of 8 and 9.
    let units = [(here, 0), (here, 8), (there, 0), (there, 8)];
    let hosts = units.map(|(key, word)| b.place(key, &piece(word, 0)).unwrap().host);
    let found =
        |since| units.map(|(key, word)| b.cache.find(0, &key, word, since, all).map(|f| f.host));
    let moment = b.cache.drop_frame(1);
    assert!(!b.cache.passed(moment), "vCPU 0 may be in one");
    let old = b.cache.now();
    assert_eq!(b.cache.drop_frame(1), moment, "nothing new to wait for");
    assert_eq!(found(b.cache.now()), [None; 4], "nobody has compared them");
    b.cache.compare(1, old, &WORDS);
    assert_eq!(
        found(b.cache.now()),
        [None; 4],
        "the copy was from between the two"
    );
    b.cache.compare(2, b.cache.now(), &WORDS);
    assert_eq!(found(b.cache.now()), [None; 4], "it was of another frame");
    let new = b
        .cache
        .place(here, b.cache.now(), None, &image(&piece(4, 0)), &b.at);
    assert_eq!(
        new,
        Err(PlaceError::Overtaken),
        "beside units that may be wrong"
    );
    let mut words = WORDS;
    words[9] = 0;
    b.cache.compare(1, b.cache.now(), &words);
    let [first, _, third, _] = hosts.map(Some);
    assert_eq!(found(b.cache.now()), [first, None, third, None]);
    // A frame without units is not remembered as changed.
    b.cache.drop_frame(1);
    b.cache.make_room(&key(0, A), 0, BITE, &mut || false);
    assert!(b.cache.inner.lock().changed.is_empty());
}

#[test]
fn a_vcpu_in_code_that_changed_goes_on_there_until_it_is_quiet() {
    let b = bench();
    let (here, elsewhere) = (key(1, A), key(2, B));
    let table = b.table();
    // A loop in the page, and a way to it from another page.
    let first = b.place(here, &piece(0, 32)).unwrap();
    let second = b.place(here, &piece(8, 0)).unwrap();
    let before = b.place(elsewhere, &piece(0, A as i64 - B as i64)).unwrap();
    let [out, back, way] = [first, second, before].map(|found| b.asked(found));
    assert!(b.cache.link(out, second) && b.cache.link(back, first) && b.cache.link(way, first));
    b.cache.enter(table, first);
    let stays = || jump(first.host + 3) == second.host && jump(second.host + 3) == first.host;

    // vCPU 0 is in the loop, and another one changes it.
    b.cache.quiet(0);
    let moment = b.cache.drop_frame(1);
    assert!(stays() && !b.cache.passed(moment), "the `dsb` waits for it");
    let ways = |to| jump(before.host + 3) == to || hits(table, A);
    assert!(!ways(first.host), "nobody comes there any more");
    // A third one comes there before vCPU 0 is quiet.
    let mut words = WORDS;
    words[8] = 0;
    b.cache.compare(1, b.cache.now(), &words);
    assert!(!b.cache.passed(moment));
    assert!(
        !b.cache.reclaim(&mut b.cache.inner.lock()),
        "vCPU 0 may be in it"
    );
    assert_eq!(read::<3>(second.host), [0x90; 3]);

    b.cache.quiet(0);
    assert!(b.cache.passed(moment));
    let again = b.find(&here, 0).unwrap();
    assert_eq!((again.host, b.find(&here, 8)), (first.host, None));
    assert_eq!(b.asked(again), out, "what it led to is gone");
    // What was found before is no way back.
    b.cache.enter(table, first);
    b.cache.enter(table, second);
    assert!(!b.cache.link(b.asked(before), first) && !b.cache.link(out, second));
    assert!(!ways(first.host) && !hits(table, A + 32));
}

#[test]
fn code_that_changed_and_changed_back_is_only_what_was_made_of_the_last_words() {
    let b = bench();
    let key = key(1, A);
    let first = b.place(key, &piece(0, 0)).unwrap();
    // The guest writes others and runs them, which is allowed to run the old ones.
    let mut others = WORDS;
    (others[0], others[1], others[8]) = (1, 2, 3);
    let place = |unit| {
        b.cache.place(
            key,
            b.cache.now(),
            None,
            &Image::new(unit, &others).unwrap(),
            &b.at,
        )
    };
    place(&piece(8, 0)).unwrap();
    // It writes the first ones again, and only now says so.
    b.cache.drop_frame(1);
    b.cache.compare(1, b.cache.now(), &WORDS);
    assert_eq!(b.find(&key, 0).map(|found| found.host), Some(first.host));
    assert_eq!(b.find(&key, 8), None, "it was made of the others");
}

#[test]
fn a_word_that_met_tags_is_counted_from_its_own_page_of_4_kib() {
    let b = bench();
    let here = key(0x5001, 0x9000);
    let placed = b.place(here, &piece(4, 0)).unwrap();
    let met = b.origin(placed.host + 3).unwrap();
    assert!(!b.cache.met(&met));
    assert!(b.cache.met(&met));
    let mut words = vec![9];
    b.cache.tagged(here.frame, &mut words);
    assert_eq!(words, [5]);
}

#[test]
fn a_word_that_met_tags_is_told_to_whoever_translates_its_frame() {
    let b = bench();
    let tagged = |frame| {
        let mut words = vec![9];
        b.cache.tagged(frame, &mut words);
        words
    };
    let origin = |found: Found| b.origin(found.host + 3).unwrap();
    let here = key(0x4000, 0x8000);
    let digest = PageDigest(1);
    let [first, other] = [4, 8].map(|word| b.place(here, &piece(word, 0)).unwrap());
    b.set_digest(&here, digest);

    // Its second word: the first time may be the last.
    let met = origin(first);
    assert!(!b.cache.met(&met));
    assert_eq!((b.find(&here, 4), tagged(0x4000)), (Some(first), vec![]));
    assert!(b.cache.met(&met));
    assert_eq!((b.find(&here, 4), tagged(0x4000)), (None, vec![5]));
    assert_eq!(b.find(&here, 8), Some(other), "met none");
    // Another vCPU may still be in the unit, whose slot may be another's by then.
    let again = b.place(here, &piece(4, 0)).unwrap();
    assert!(b.cache.met(&met));
    assert_eq!(b.find(&here, 4), Some(again));

    // One of a translation from before drops at once, and takes the page along.
    let there = key(0x4000, 0xc000);
    let late = b.place(there, &piece(4, 0)).unwrap();
    b.set_digest(&there, digest);
    assert!(b.cache.met(&origin(late)));
    assert_eq!(b.find(&there, 4), None);
    assert_eq!(b.cache.digest(&there), Some(digest), "for the file");

    assert!(
        b.cache.met_unknown(&origin(other)),
        "it knew nothing, so once is enough"
    );
    assert_eq!((b.find(&here, 8), tagged(0x4000)), (None, vec![5, 9]));
    assert_eq!(tagged(0x8000), []);
    let _ = b.cache.drop_frame(0x8000);
    assert_eq!(tagged(0x4000), [5, 9]);
    let _ = b.cache.drop_frame(0x4000);
    b.cache.compare(0x4000, b.cache.now(), &WORDS);
    assert_eq!(
        tagged(0x4000),
        [5, 9],
        "the unit that is left is of the same words"
    );
    b.change(0x4000);
    assert_eq!(tagged(0x4000), [], "they are other words now");

    // Where no unit is left to compare, they may be.
    let last = origin(b.place(here, &piece(4, 0)).unwrap());
    assert!(b.cache.met(&last), "it was met before");
    assert_eq!((b.find(&here, 4), tagged(0x4000)), (None, vec![5]));
    let _ = b.cache.drop_frame(0x4000);
    assert_eq!(tagged(0x4000), []);
}

#[test]
fn slots_and_exits_are_used_again() {
    let b = bench();
    let mut unit = piece(0, 0);
    unit.code.extend([0x90, 0x90, 0x90, JMP, 0, 0, 0, 0]);
    unit.exits.push(Exit {
        host: 11,
        target: 0,
        stays: false,
    });
    for _ in 0..10 {
        for frame in 0..3 {
            b.place(key(frame, A), &unit).unwrap();
        }
        for frame in 0..3 {
            b.change(frame);
        }
    }
    // Nobody is waited for, so each page is freed before the next is cut, but for the last.
    let inner = b.cache.inner.lock();
    assert!(inner.placed.len() <= 4, "{}", inner.placed.len());
    assert!(inner.links.len() <= 8, "{}", inner.links.len());
}

/// A browser that ends leaves a third of the units, and with them of the links, all over their numbers.
#[cfg(not(feature = "orders"))]
#[test]
fn links_that_are_left_go_together_and_give_their_memory_back() {
    let b = bench_of(1 << 20);
    let to = b.place(key(1, A), &piece(0, 0)).unwrap();
    let exits: Vec<_> = (0..200)
        .map(|n| {
            let page = B + n * PAGE;
            let by = A.wrapping_sub(page) as i64;
            let exit = b.asked(b.place(key(2 + n, page), &piece(0, by)).unwrap());
            assert!(b.cache.link(exit, to));
            exit
        })
        .collect();
    let most = b.cache.inner.lock().links.bytes();
    let goes = |n: u64| n * 7 % 10 < 8;
    (0..200).filter(|&n| goes(n)).for_each(|n| b.change(2 + n));
    b.cache.assert_books(&b.at);
    // Whoever places something moves a few of them.
    for n in 0..100 {
        b.place(key(300, A + PAGE * (1 + n)), &piece(0, 0)).unwrap();
    }
    b.cache.assert_books(&b.at);
    let bytes = b.cache.inner.lock().links.bytes();
    assert!(bytes <= most / 2, "{bytes} of {most}");
    for (n, exit) in (0..).zip(exits).filter(|&(n, _)| !goes(n)) {
        let (level, exit) = b.cache.place_of(exit).unwrap();
        let inner = b.cache.inner.lock();
        let link = inner.link_of(level, exit).unwrap();
        assert_eq!((link.exit, link.to()), (exit, to.unit.slot), "{n}");
    }
}

/// It may be from before other code came to the place.
#[test]
fn no_place_but_that_of_an_exit_is_linked() {
    let b = bench();
    let from = b.place(key(1, A), &piece(0, PAGE as i64)).unwrap();
    let to = b.place(key(2, A + PAGE), &piece(0, 0)).unwrap();
    let exit = b.asked(from);
    let code = from.host..from.host + 64;
    let others = [0, u64::MAX].into_iter().chain(code);
    for other in others.filter(|&other| other != exit.0) {
        assert!(!b.cache.link(ExitId(other), to), "{other:x}");
    }
    assert!(b.cache.link(exit, to));
}

#[test]
fn a_link_that_was_cut_is_known_by_its_reason_when_it_is_made_again() {
    let b = bench();
    let (here, there) = (key(1, A), key(2, B));
    let from = b.place(here, &piece(0, (B - A) as i64)).unwrap();
    let to = b.place(there, &piece(0, 0)).unwrap();
    let place = |exit| b.cache.place_of(exit).unwrap();
    let (level, exit) = place(b.asked(from));
    let made = |exit| b.cache.inner.lock().tell_made(level, exit, regret::now());
    let known = |by: [bool; 3]| by.map(|by| by && regret::ON);
    let link = |from: Found, to| assert!(b.cache.link(b.asked(from), to));
    link(from, to);
    assert_eq!(made(exit), [false; 3], "it is made for the first time");

    b.cache.inner.lock().sleep(&there);
    assert_eq!(made(exit), known([false, true, false]));
    assert_eq!(made(exit), [false; 3], "it counts once");

    b.cache.inner.lock().wake(&there);
    link(from, b.find(&there, 0).unwrap());
    b.change(1);
    b.cache.drop_changed(same);
    let from = b.place(here, &piece(0, (B - A) as i64)).unwrap();
    // The unit is another one, at another place perhaps.
    assert_eq!(made(place(b.asked(from)).1), known([true, false, false]));
}

/// Most units have some that nobody ever takes.
#[test]
fn only_a_linked_exit_has_a_record() {
    let b = bench();
    let from = b.place(key(1, A), &piece(0, PAGE as i64)).unwrap();
    let to = b.place(key(2, A + PAGE), &piece(0, 0)).unwrap();
    assert_eq!(b.cache.inner.lock().links.len(), 0);
    let exit = b.asked(from);
    for _ in 0..3 {
        assert!(b.cache.link(exit, to));
    }
    assert_eq!(b.cache.inner.lock().links.len(), 1);
}

#[test]
fn a_drop_waits_for_a_unit_that_was_dropped_for_another_reason() {
    let b = bench();
    b.cache.quiet(0);
    b.place(key(1, A), &piece(0, 0)).unwrap();
    // Dropped to make room, with vCPU 0 still in it; then its bytes change.
    let room = b.cache.make_room(&key(0, A), 0, 0, &mut || false);
    assert_eq!(b.cache.drop_frame(1), room);
    assert_eq!(b.cache.drop_changed(same), room);
    assert!(!b.cache.passed(room));
    assert!(
        b.cache.passed(b.cache.drop_frame(2)),
        "that is another frame's"
    );
    b.cache.quiet(0);
    assert!(b.cache.passed(b.cache.drop_frame(1)));
}

#[test]
fn a_search_for_changed_units_waits_for_what_others_dropped_meanwhile() {
    const UNITS: u64 = 4096;
    let b = bench_of(UNITS as usize * 64);
    b.cache.quiet(0);
    for frame in 0..UNITS {
        b.place(key(frame, A), &piece(0, 0)).unwrap();
    }
    // The last unit's words have changed. Either call may be the one that drops it.
    let last = UNITS - 1;
    let [ready, searching] = [false; 2].map(AtomicBool::new);
    let moment = std::thread::scope(|scope| {
        scope.spawn(|| {
            ready.store(true, Ordering::Relaxed);
            while !searching.load(Ordering::Relaxed) {
                core::hint::spin_loop();
            }
            b.cache.drop_frame(last);
        });
        while !ready.load(Ordering::Relaxed) {
            core::hint::spin_loop();
        }
        b.cache.drop_changed(|key, word, to| {
            searching.store(true, Ordering::Relaxed);
            same(key, word, to) && key.frame != last
        })
    });
    assert!(b.find(&key(last, A), 0).is_none());
    assert!(!b.cache.passed(moment), "vCPU 0 may still be in it");
    b.cache.quiet(0);
    assert!(b.cache.passed(moment));
}

#[test]
fn who_goes_in_is_kept_out_by_what_is_waited_for_and_not_by_what_makes_room() {
    let b = bench();
    b.cache.quiet(0);
    let moment = b.cache.drop_table(EL0);
    b.cache.go_in(0);
    assert_eq!(b.cache.missed(0), None, "room for another");
    assert!(!b.cache.let_go(moment), "it is in code");
    b.cache.come_out(0);
    assert!(b.cache.let_go(moment));
    b.cache.go_in(0);
    assert_eq!(b.cache.missed(0), Some(moment));
    b.cache.come_out(0);
    b.cache.quiet(0);
    b.cache.go_in(0);
    assert_eq!(b.cache.missed(0), None);
    assert!(b.cache.let_go(moment));
}

#[test]
fn a_quiet_before_the_cut_does_not_count() {
    let b = bench();
    b.cache.quiet(0);
    b.place(key(1, A), &piece(0, 0)).unwrap();
    // The drop is noted by now, but vCPU 0 can still get to the unit.
    let moment = b.cache.drop_changed(|_, _, _| {
        b.cache.quiet(0);
        false
    });
    assert!(!b.cache.passed(moment));
}

#[test]
fn a_vcpu_that_is_away_is_not_waited_for() {
    let b = bench();
    b.cache.quiet(0);
    b.place(key(1, A), &piece(0, 0)).unwrap();
    b.place(key(2, A), &piece(0, 0)).unwrap();
    b.cache.away(0);
    let moment = b.cache.drop_frame(1);
    assert!(b.cache.passed(moment));
    b.cache.quiet(0);
    assert!(b.cache.passed(moment));
    assert!(!b.cache.passed(b.cache.drop_frame(2)));
    assert!(
        b.cache.passed(b.cache.drop_frame(3)),
        "nothing was made of it"
    );
}

#[test]
fn only_a_units_own_code_has_rows() {
    let b = bench();
    let found = b.place(key(1, A), &piece(0, 0)).unwrap();
    let word = |at: u64| b.cache.find_host(found.host + at).map(|(_, row)| row.word);
    assert_eq!(
        [0, 2, 3, 7, 8, 64].map(word),
        [Some(0), Some(0), Some(1), Some(1), None, None]
    );
    assert_eq!(b.cache.find_host(found.host - 1), None);
}

#[test]
fn a_pair_of_a_return_stack_names_the_call_in_front_of_it() {
    let b = bench();
    let key = key(1, A);
    let found = b.place(key, &piece(0, 0)).unwrap();
    let call = |at: u64, word: u32| b.cache.call([found.host + at, key.pc(word)]);
    // The host's call ends where the first row does.
    assert_eq!(call(3, 1), Some((key, 0)));
    assert_eq!(call(8, 2), Some((key, 1)));
    // Another unit has the memory by now, or it never was a pair.
    assert_eq!(call(3, 2), None);
    assert_eq!(call(0, 1), None);
    assert_eq!(b.cache.call([0, 1]), None);
}

#[test]
fn the_origin_of_code_is_its_instruction_and_where_the_registers_are() {
    let b = bench();
    let mut unit = piece(6, 0);
    let homes = [Home::Reg(3); 32];
    unit.maps = vec![RegisterMap {
        x: homes,
        v: homes,
        made: Vec::new(),
    }];
    unit.side[1].map = MapId(1);
    let mut words = WORDS;
    words[7] = 0xd503_201f;
    let key = key(1, A);
    b.cache
        .place(
            key,
            b.cache.now(),
            None,
            &Image::new(&unit, &words).unwrap(),
            &b.at,
        )
        .unwrap();
    let host = b.find(&key, 6).unwrap().host;
    let first = b.origin(host + 2).unwrap();
    assert_eq!(
        (first.start, first.pc, first.instruction),
        (host, A + 24, Some(7))
    );
    assert_eq!((first.key, first.map), (key, None));
    let second = b.origin(host + 3).unwrap();
    assert_eq!(
        (second.start, second.pc, second.instruction),
        (host + 3, A + 28, Some(words[7]))
    );
    assert_eq!(second.map, unit.maps.first().map(Homes::of));

    // A fault before what is done once, and one behind it.
    let mut once = second;
    once.row.commit = 2;
    let on = [0, 1, 2, 5].map(|at| once.mended(once.start + at) - once.start);
    assert_eq!(on, [0, 0, 2, 5]);
}

#[test]
fn a_vcpu_learns_where_it_left_a_unit_while_others_place_and_drop_units() {
    let b = bench();
    b.cache.quiet(0);
    // The lock is given away in each turn, and a thread that does so on a busy machine may be without a CPU for some milliseconds. So
    // it is over after so long as well, but not before the vCPU has been in a unit.
    let (left, done) = (AtomicU64::new(0), AtomicBool::new(false));
    let end = Instant::now() + Duration::from_secs(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for turn in 0_u64.. {
                let is_enough = turn >= 20_000 || Instant::now() > end;
                if is_enough && left.load(Ordering::Relaxed) > 0 {
                    break;
                }
                let frame = turn % 48;
                match b.cache.place(
                    key(frame, A),
                    b.cache.now(),
                    None,
                    &image(&piece(frame as u32, 0)),
                    &b.at,
                ) {
                    Ok(_) => {}
                    Err(PlaceError::Full(_)) => std::thread::yield_now(),
                    Err(error) => panic!("{error:?}"),
                }
                b.change((turn * 7) % 48);
            }
            done.store(true, Ordering::Relaxed);
        });
        for turn in 0_u64.. {
            if done.load(Ordering::Relaxed) {
                break;
            }
            b.cache.quiet(0);
            let its = key(turn % 48, A);
            let Some(found) = b.find(&its, its.frame as u32) else {
                continue;
            };
            for _ in 0..turn % 64 {
                core::hint::spin_loop();
            }
            let origin = b.origin(found.host + 3).unwrap();
            assert_eq!((origin.key, origin.start), (its, found.host + 3));
            assert_eq!(origin.pc, found.pc + 4);
            left.fetch_add(1, Ordering::Relaxed);
        }
    });
}

#[test]
fn only_a_drop_of_tables_has_a_vcpu_ask_for_its_table_again() {
    let b = bench();
    b.cache.quiet(0);
    let to = b.place(key(1, A), &piece(0, 0)).unwrap();
    let mut table = b.table();
    let mut seen = b.cache.tables_dropped();
    type Act = fn(&Cache) -> Moment;
    let cases: [(Act, bool); 4] = [
        (|c| c.unmark(Some(&only(5)), A..=A), false),
        (|c| c.drop_frame(1), false),
        (|c| c.forget(None, only(5), EVERYWHERE), false),
        (|c| c.drop_table(EL0), true),
    ];
    for (case, (act, again)) in cases.into_iter().enumerate() {
        act(&b.cache);
        b.cache.quiet(0);
        let now = b.cache.tables_dropped();
        assert_eq!(now != seen, again, "{case}");
        if again {
            (table, seen) = (b.table(), now);
        }
        b.cache.compare(1, b.cache.now(), &WORDS);
        let to = b.find(&key(1, A), 0).unwrap_or(to);
        assert!(b.cache.enter(table, to), "{case}: the table is in use");
    }
}

#[test]
fn the_table_asked_for_longest_ago_makes_room_and_waits_for_the_vcpus_in_it() {
    let b = bench();
    b.cache.quiet(0);
    // Room for 16 tables of 256 bytes.
    let table = |n: u32| b.cache.table(Ctx(n << 8));
    let [first, second] = [0, 1].map(|n| table(n).unwrap());
    for n in 2..16 {
        table(n).unwrap();
    }
    assert!(table(16).is_none());
    assert_eq!(table(0), Some(first));
    let moment = b.cache.drop_table(EL0);
    assert!(!b.cache.passed(moment));
    assert!(table(1).is_none(), "a vCPU is in it");
    let found = b.place(key(1, A), &piece(0, 0)).unwrap();
    assert!(b.cache.enter(first, found) && !b.cache.enter(second, found));
    b.cache.quiet(0);
    assert!(b.cache.passed(moment));
    assert_eq!(table(0), Some(first), "it was asked for again before");
    assert_eq!(table(16).unwrap().at, second.at);
    assert!(table(1).is_none());
    // Nor does a unit of that context get into the table that is there now.
    let its = Key {
        ctx: Ctx(1 << 8),
        ..key(2, B)
    };
    let found = b.place(its, &piece(0, 0)).unwrap();
    assert!(!b.cache.enter(second, found), "it is another's");
    // The kernel's have room of their own.
    assert!(b.cache.table(EL1).is_some());
}

#[test]
fn a_large_table_is_made_in_parts_with_room_for_others_between_them() {
    // The first table of a context has 256 bytes here, the second one 128 KiB: five parts, and there is room for two of them.
    const SECOND: u32 = 8192;
    let [user, kernel] = levels(CODE, 260 << 10);
    let at = At(user.code.run(0));
    let cache = Cache::new(user, kernel, 3, 16).backed(SECOND);
    let b = Bench { cache, at };
    let ctx = |n: u32| Ctx(n << 8);
    let mut found = None;
    let make = |n, found: &mut Option<Found>| {
        for part in 0..64 {
            match b.cache.begin_table(ctx(n)) {
                Lookups::There(table) => return (part, table),
                Lookups::Unfinished => {}
                Lookups::Full => panic!("no room for {n}"),
            }
            if part == 1 {
                // The cache is as good as ever for the others.
                *found = Some(b.place(key(1, A), &piece(0, 0)).unwrap());
                assert!(b.cache.table(EL1).is_some());
            }
        }
        panic!("{n} is never there");
    };
    // Nobody finds a thing in it, wherever an address may lead.
    let is_empty = |table: Table| {
        let mut firsts = (0..16).map(|n| n * 4);
        let mut seconds = (0..u64::from(SECOND)).map(|n| n * 4);
        assert!(firsts.all(|pc| b.cache.look_up(table, pc).is_none()));
        assert!(seconds.all(|pc| b.cache.look_up_second(table, pc).is_none()));
    };
    let (parts, first) = make(0, &mut found);
    assert_eq!(parts, 4);
    is_empty(first);
    assert!(b.cache.enter(first, found.unwrap()));
    assert!(b.cache.look_up_second(first, A).is_some());

    // One is begun for a program and finished for another, which has it alone.
    assert_eq!(b.cache.begin_table(ctx(1)), Lookups::Unfinished);
    let (parts, second) = make(2, &mut None);
    assert_eq!((parts, second.ctx()), (3, ctx(2)));
    assert_eq!(b.cache.table(ctx(2)), Some(second));
    assert_eq!(b.cache.begin_table(ctx(1)), Lookups::Full);

    // The memory of one that had something in it is as good as new.
    b.cache.drop_table(EL0);
    for cpu in 0..3 {
        b.cache.quiet(cpu);
    }
    let (parts, again) = make(1, &mut None);
    assert_eq!((parts, again.at), (4, first.at));
    is_empty(again);
    assert!(b.cache.look_up(again, A).is_none() && b.cache.look_up_second(again, A).is_none());
}

#[test]
fn a_region_with_a_stub_that_returns_is_refused() {
    let map = RegisterMap {
        x: [Home::Slot; 32],
        v: [Home::Slot; 32],
        made: Vec::new(),
    };
    let with = |id| Unit {
        code: vec![0xcc; 16],
        used: core::iter::once(0..1).collect(),
        entries: vec![EntryPoint { word: 0, host: 0 }],
        side: vec![Row {
            host: 0,
            word: 0,
            len: 1,
            flags: FlagsAt::Saved,
            map: MapId(1),
            commit: u16::MAX,
            enter: false,
        }],
        maps: vec![map.clone()],
        relocs: vec![Reloc::Stub { at: 4, id }],
        is_region: true,
        ..Unit::default()
    };
    let made = |id| Image::new(&with(id), &[0; 1024]).err();
    assert_eq!(made(Stub::Lookup), None);
    assert_eq!(made(Stub::Op(0)), Some(Malformed::Relocs));
}

#[test]
fn a_unit_with_words_past_its_page_is_refused() {
    let made = Image::new(&piece(4095, 0), &WORDS);
    assert_eq!(made.err(), Some(Malformed::Used));
}

#[test]
fn others_have_the_caches_lock_while_a_tlbi_for_a_page_waits_for_its_run() {
    let (b, marks) = marking();
    b.place(key(1, A), &piece(0, 0)).unwrap();
    let runs = Arc::clone(&b.cache.inner.lock().runs.as_ref().unwrap().runs);
    let wait = |millis| std::thread::sleep(Duration::from_millis(millis));
    std::thread::scope(|scope| {
        let tlbi = runs.hold(0, || {
            let tlbi = scope.spawn(|| b.cache.unmark(None, A..=A));
            wait(20);
            let is_free = |_| {
                wait(1);
                b.cache.inner.try_lock().is_some()
            };
            // Or it would never end.
            assert!((0..1000).any(is_free) && !tlbi.is_finished());
            tlbi
        });
        assert_ne!(tlbi.join().unwrap(), Moment::PAST);
    });
    assert_eq!(marks[0][0].load(Ordering::SeqCst), 0);
}

#[cfg(feature = "checks")]
#[test]
fn a_mark_is_as_old_as_the_walk_that_it_came_by() {
    let (b, _) = marking();
    let page = key(1, A);
    b.place(page, &piece(0, 0)).unwrap();
    let find = |cpu| b.cache.find(cpu, &page, 0, b.cache.now(), all).unwrap();
    let marked = |cpu| {
        // Each call looks through some of the numbers.
        let mut place = Place::FIRST;
        (0..MARKS / checks::NUMBERS).find_map(|_| b.cache.marked(cpu, false, &mut place))
    };
    let since = |cpu| {
        let marked = marked(cpu).unwrap();
        b.cache
            .walked(cpu, marked.number, &page)
            .unwrap()
            .1
            .unwrap()
    };
    for cpu in 0..2 {
        find(cpu);
    }
    // One that takes it from vCPU 1, while the vCPU that sends it looks and keeps its own.
    let first = b.cache.tlbi();
    assert!([0, 1].iter().all(|&cpu| since(cpu) <= first));
    let look = &mut |pages: &mut [Asked]| all(pages);
    let sender = Some(Sender { cpu: 0, look });
    b.cache.unmark_by(sender, Some(&only(5)), A..=A);
    assert!(marked(1).is_none());
    find(1);
    assert!([0, 1].iter().all(|&cpu| since(cpu) > first));
    // Nobody looks for one that is for something else, nor to find the page by the mark that it has.
    let second = b.cache.tlbi();
    b.cache.unmark(Some(&only(5)), B..=B);
    find(0);
    assert!([0, 1].iter().all(|&cpu| since(cpu) <= second));
}

#[cfg(feature = "checks")]
#[test]
fn each_flaw_of_a_unit_and_of_a_way_to_it_is_seen() {
    const PC: u64 = 0x4_0000;
    let (b, _) = marking();
    let (from, to) = (key(0x8000, PC), key(0xc000, PC + PAGE));
    let looks = |host, words: &[u32]| b.cache.look_over(host, &b.at, |_| words).unwrap().2;
    let from = b.place(from, &piece(0, PAGE as i64)).unwrap();
    let to = b.place(to, &piece(0, 0)).unwrap();
    assert!(b.cache.link(b.asked(from), to));
    let table = b.table();
    assert!(b.cache.enter(table, to));
    assert_eq!([from, to].map(|it| looks(it.host, &WORDS)), [None; 2]);
    let table_flaw = || (0..4).find_map(|turn| b.cache.look_over_table(table.ctx(), turn));
    assert_eq!(table_flaw(), None);

    // Other words, until somebody says so.
    let other = WORDS.map(|word| word ^ 1);
    let of_words = || match looks(to.host, &other) {
        Some(Flaw::Words(other)) => other,
        flaw => panic!("{flaw:?}"),
    };
    assert_eq!(of_words().lines, [1, 0, 0, 0]);

    let start = b.at.0;
    let change = |host: u64, more: u8| {
        let mut inner = b.cache.inner.lock();
        let area = &mut inner.code[0].area;
        let at = (host - start) as u32;
        let byte = area.bytes(at, 1)[0];
        area.copy(at, &[byte.wrapping_add(more)]);
    };
    let seen = |host: u64, unit: Found| {
        change(host, 1);
        let flaw = looks(unit.host, &WORDS);
        change(host, u8::MAX);
        assert_eq!(looks(unit.host, &WORDS), None);
        flaw
    };
    let flaw = seen(from.host + 1, from);
    let (is, was) = (0x91, 0x90);
    assert_eq!(flaw, Some(Flaw::Code { at: 1, is, was }));
    // The displacement of its jump, and then the mark that the gate of the other asks for.
    let flaw = seen(from.host + 4, from);
    assert!(matches!(flaw, Some(Flaw::Exit { pc, .. }) if pc == to.pc));
    let gate = to.host - u64::from(FRONT_GATE_LEN);
    assert_eq!(
        seen(gate + 2, to),
        Some(Flaw::Gate {
            pc: to.pc,
            host: gate
        })
    );

    let host = to.host;
    let entry = Entry { pc: to.pc, host };
    let write = |entry| {
        let mut inner = b.cache.inner.lock();
        let at = inner.lookups[0].at + entry_offset(to.pc, table.mask);
        inner.tables[0].area.store_entry(at, entry);
    };
    // Past the gate.
    write(entry);
    assert_eq!(table_flaw(), Some(Flaw::Entry { pc: to.pc, host }));
    write(Entry {
        host: gate,
        ..entry
    });
    assert_eq!(table_flaw(), None);

    // Who has slept has other gates later, and no links from other pages.
    b.cache.forget(None, SpaceId::all_of(0), EVERYWHERE);
    assert_eq!([from, to].map(|it| looks(it.host, &WORDS)), [None; 2]);

    // A unit is as old as the last copy that it was right in.
    let began = b.cache.now();
    assert!(of_words().since <= began);
    b.cache.drop_frame(0xc000);
    b.cache.compare(0xc000, b.cache.now(), &WORDS);
    let again = b.find(&key(0xc000, PC + PAGE), 0).unwrap();
    assert_eq!(again.host, to.host);
    assert!(of_words().since > began);
}

/// A page that slept wakes, and somebody may still be in it from before. Once a link leads there that is noted with its earlier moment
/// behind what went since. A `TLBI` waits for who is in the page that went, though all were quiet since the first one slept.
#[test]
fn a_tlbi_waits_for_who_is_in_a_page_that_slept_before_an_older_one_woke() {
    let (b, _) = marking();
    let (first, second) = (key(1, A), key(2, B));
    for page in [first, second] {
        b.place(page, &piece(0, 0)).unwrap();
    }
    let third = B + PAGE;
    let leads_there = piece(0, A.wrapping_sub(third).cast_signed());
    let from = b.place(key(4, third), &leads_there).unwrap();
    let sleep = |page| {
        let mut inner = b.cache.inner.lock();
        b.cache.put_to_sleep(&mut inner, page);
        inner.pages[&page].slept
    };
    for cpu in 0..3 {
        b.cache.quiet(cpu);
    }
    let early = sleep(first);
    b.cache.quiet(1);
    let late = sleep(second);
    let to = b.find(&first, 0).unwrap();
    assert!(b.cache.link(b.asked(from), to));
    let last = b
        .cache
        .inner
        .lock()
        .retired
        .iter()
        .next_back()
        .map(|&(at, _)| at);
    assert_eq!(last, Some(early), "it is noted behind the other");
    for cpu in [0, 2] {
        b.cache.quiet(cpu);
    }
    assert!(b.cache.passed(early) && !b.cache.passed(late));
    let moment = b.cache.unmark(None, B..=B);
    assert!(!b.cache.passed(moment), "vCPU 1 may be there");
}

#[test]
fn a_table_is_read_again_only_where_somebody_may_have_written() {
    let entries = vec![(3, 30), (7, 70), (600, 6), (601, 7)];
    let its = OfTable::new(0, 1, entries.clone());
    // Which entries were read, and whether it says the same.
    let ask = |its: &OfTable, words: [Option<u64>; 4], now: &[(u16, u64)]| {
        let mut read = Vec::new();
        let word = |at: u16| words[usize::from(at) / 512];
        let is_same = its.is_same(word, |at| {
            read.push(at);
            now.iter().find(|entry| entry.0 == at).map(|entry| entry.1)
        });
        (is_same, read)
    };
    let all = vec![3, 7, 600, 601];
    // As long as nobody would know that it was written, it is read each time.
    for _ in 0..2 {
        let nobody = ask(&its, [None; 4], &entries);
        assert_eq!(nobody, (true, all.clone()));
    }
    let mut words = [Some(8), Some(9), None, None];
    assert_eq!(ask(&its, words, &entries), (true, all.clone()));
    assert_eq!(ask(&its, words, &entries), (true, vec![]));
    // Somebody writes to the second 4 KiB, first the same as before.
    words[1] = Some(10);
    assert_eq!(ask(&its, words, &entries), (true, vec![600, 601]));
    assert_eq!(ask(&its, words, &entries), (true, vec![]));
    let mut other = entries.clone();
    other[3].1 = 0;
    words[1] = Some(11);
    for _ in 0..2 {
        assert_eq!(ask(&its, words, &other), (false, vec![600, 601]));
    }
    // It is put back, which somebody has to look at.
    words[1] = Some(12);
    assert_eq!(ask(&its, words, &entries), (true, vec![600, 601]));
    assert_eq!(ask(&its, words, &entries), (true, vec![]));
    // While somebody may be writing there, nobody would know.
    words[1] = None;
    assert_eq!(ask(&its, words, &other), (false, vec![600, 601]));
    // What is known of it is not known of a copy, which somebody changes.
    words[1] = Some(12);
    let copy = its.clone();
    assert_eq!(ask(&copy, words, &entries), (true, all));
    assert_eq!(ask(&its, words, &entries), (true, vec![]));
    // Nor of what it says once that is changed in place, as where nobody else has it.
    let mut its = its;
    its.entries_mut()[1].1 = 0;
    assert_eq!(ask(&its, words, &entries), (false, vec![3, 7]));
}

/// One with pages of 64 KiB, which a guest can ask for though it is told that there are none.
#[test]
fn a_table_that_is_longer_than_the_words_for_it_is_read_each_time() {
    let entries = [(3, 30), (2048, 6), (8191, 7)];
    let its = OfTable::new(0, 1, entries.to_vec());
    let ask = |now: [(u16, u64); 3]| {
        let mut read = 0;
        let is_same = its.is_same(
            |_| Some(8),
            |at| {
                read += 1;
                now.iter().find(|entry| entry.0 == at).map(|entry| entry.1)
            },
        );
        (is_same, read)
    };
    for _ in 0..2 {
        assert_eq!(ask(entries), (true, 3));
    }
    let mut other = entries;
    other[2].1 = 0;
    assert_eq!(ask(other), (false, 3));
}

/// Each has pages of its own at the addresses of one table. A page of the one that begins once came to the runs of others, one after the other.
#[test]
fn a_program_that_begins_takes_no_page_apart_from_those_of_others() {
    for (programs, pages) in [(8, 3), (40, 3), (20, 20), (40, 20)] {
        let (b, _) = marking_in(bench_of(1 << 18));
        let keys = |which: u64| {
            let its = which * pages..(which + 1) * pages;
            its.map(|n| key(n + 1, A + n * PAGE))
        };
        let mut owns: Vec<Own> = (0..programs)
            .map(|which| Own {
                pages: keys(which)
                    .map(|key| (key.va_page, (key.frame, key.frame)))
                    .collect(),
                table: 10 + which * 7 % 41,
                alone: true,
                ..Own::default()
            })
            .collect();
        for round in 0..2 {
            for (which, own) in (0..programs).zip(&mut owns) {
                b.cache.go_to(0, SpaceId::own(which as u16 + 1, 0));
                for key in keys(which) {
                    let now = b.cache.now();
                    if round == 0 {
                        let image = &image(&piece(0, 0));
                        b.cache.place(key, now, None, image, &b.at).unwrap();
                    }
                    assert!(b.cache.find_by(0, &key, 0, now, own).is_some());
                    (0..3).for_each(|cpu| b.cache.quiet(cpu));
                }
            }
        }
        assert_eq!(b.cache.tally().split, [0, 0], "{programs}, {pages}");
    }
}
