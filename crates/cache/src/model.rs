//! Several vCPUs run, link and look up units in a small area while others change the bytes and the
//! mappings the units were made from. No CPU executes the code: each vCPU here is a thread that reads
//! a unit's stamp, follows its jump, and checks that what it is in is what it may be in.
extern crate std;

use core::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::vec;

use unit::{CALL, EntryPoint, Exit, FlagsAt, JMP, MapId, Reloc, SpaceId, Unit};

use super::*;
use crate::area::load_16;
use crate::chunks::CHUNK;
use crate::queue::BLOCK;
use crate::tests::{At, MARKED, levels, marks};
use crate::x86::{EXIT_CALL, EXIT_LEN, INT3, REGION_OPCODE};

/// Turns of the vCPUs between two drops of a thread that drops for no reason.
const PACE: u64 = 8;
/// So many turns the vCPUs may be ahead of the changes. Where other work has the host's CPUs, each thread runs for a long while alone:
/// the vCPUs went through a thousand turns in which nothing was dropped, and linked 92 units in all ten rounds.
const LEAD: u64 = 64;
/// Two of them have one ASID, with other tables.
const SPACES: usize = 4;
/// Room for lookup tables: for one, and those that vCPUs may still be in.
const TABLES: usize = 3;
/// So many a region is of at most.
const IN_REGION: u64 = 8;

/// So often the runtime has room made for one unit before it says that there is none, and the machine ends.
const MOST_TRIES: u32 = 64;

/// What a round has.
#[derive(Clone, Copy)]
struct World {
    kind: Kind,
    vcpus: usize,
    /// Turns of all vCPUs together. The test ends by them and by nothing that is chance, so it is as long wherever it runs.
    turns: u64,
    /// How often everybody stands still meanwhile.
    stands: u64,
    pages: u64,
    frames: u64,
    /// Of each page, all in one line: a change may name no other.
    words: u32,
    /// Of a lookup table.
    entries: u32,
    /// Too little for every unit there can be, so memory is used again all the time.
    code: usize,
    /// Now this runs out first, now the code area. Runs take one more [`CHUNK`]. Five are the counts of these pages.
    notes: usize,
    sizes: Sizes,
}

/// How long the units are.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sizes {
    /// All as short as they can be.
    One,
    /// Of a thousand units so many take up to 1 KiB, up to 8, up to 32 and up to [`LARGEST`].
    Many([u32; 4]),
}

/// The bytes of the largest unit, with its gate and the stubs of its exits.
const LARGEST: u32 = 128 << 10;
/// From here on one is counted as large.
const LARGE: u32 = 32 << 10;

const BARE: World = World {
    kind: Kind::Bare,
    vcpus: 4,
    turns: 40_000,
    stands: 40,
    pages: 8,
    frames: 12,
    words: 4,
    entries: 16,
    code: 64 * 60,
    notes: (6 + 5) * CHUNK + 2 * BLOCK + 512 + 20 * 700,
    sizes: Sizes::One,
};

const MARKED_PAGES: World = World {
    kind: Kind::Marked,
    notes: BARE.notes + CHUNK,
    ..BARE
};

/// Each region takes three or four times as much as a unit.
const REGIONS: World = World {
    kind: Kind::Regions,
    code: BARE.code + 64 * 40,
    notes: MARKED_PAGES.notes + 64 * 20,
    ..BARE
};

/// Six of the largest units would be all of it, so room for one is often there only in pieces, with units of all sizes between them.
const CROWDED: World = World {
    turns: 12_000,
    stands: 15,
    pages: 24,
    frames: 36,
    words: 8,
    code: 768 << 10,
    notes: REGIONS.notes + (2 << 20),
    sizes: Sizes::Many([600, 250, 110, 40]),
    ..REGIONS
};

/// As a machine has it that has run for a while: mostly short units, of far more pages than there is room for, and now and then a large one.
const LONG_FULL: World = World {
    vcpus: 8,
    turns: 16_000,
    stands: 8,
    pages: 2000,
    frames: 2040,
    words: 16,
    entries: 1024,
    code: 8 << 20,
    notes: 40 << 20,
    sizes: Sizes::Many([950, 40, 5, 5]),
    ..REGIONS
};

/// The address of a page. The first five are in one table of the last level and the next ones in another. Of thousands each has some
/// hundred, or they would be too far from each other for a branch.
fn va(page: u64) -> u64 {
    let table = if page < 5 { 0 } else { 1 + page / 500 };
    (table << 25) + page * PAGE
}

/// The page with this address.
fn page_of(pc: u64) -> u64 {
    pc % (1 << 25) / PAGE
}

const fn asid(space: usize) -> u16 {
    (space / 2) as u16
}

const fn id(space: usize) -> SpaceId {
    SpaceId::own(asid(space), (space % 2) as u8)
}

/// Where a frame is in the guest's memory.
const fn memory(frame: u64) -> u64 {
    frame * PAGE
}

/// A page's mapping: how often it changed, and the frame.
fn mapping(generation: u64, frame: u64) -> u64 {
    generation << 16 | frame
}

/// The guest: what is written now, and what a finished drop has made certain.
struct Guest {
    world: World,
    bytes: Vec<AtomicU32>,
    bytes_settled: Vec<AtomicU32>,
    maps: [Vec<AtomicU64>; SPACES],
    maps_settled: [Vec<AtomicU64>; SPACES],
    /// The frame of each generation of a mapping.
    frames: [Vec<Mutex<Vec<u64>>>; SPACES],
    /// A vCPU failed.
    stop: AtomicBool,
    /// Turns of all vCPUs in which they had a table.
    turns: AtomicU64,
    /// Changes that are finished.
    changes: AtomicU64,
    /// Everybody is to stand still, and how many do.
    is_still: AtomicBool,
    standing: AtomicUsize,
}

impl Guest {
    fn new(world: World) -> Guest {
        let map = || (0..world.pages).map(|page| AtomicU64::new(mapping(0, page)));
        let versions = || (0..world.frames).map(|_| AtomicU32::new(0)).collect();
        Guest {
            world,
            bytes: versions(),
            bytes_settled: versions(),
            maps: core::array::from_fn(|_| map().collect()),
            maps_settled: core::array::from_fn(|_| {
                (0..world.pages).map(|_| AtomicU64::new(0)).collect()
            }),
            frames: core::array::from_fn(|_| {
                let first = |page| Mutex::new(vec![page]);
                (0..world.pages).map(first).collect()
            }),
            stop: AtomicBool::new(false),
            turns: AtomicU64::new(0),
            changes: AtomicU64::new(0),
            is_still: AtomicBool::new(false),
            standing: AtomicUsize::new(0),
        }
    }

    fn is_over(&self) -> bool {
        self.turns.load(Ordering::Relaxed) >= self.world.turns || self.stop.load(Ordering::Relaxed)
    }

    fn is_ahead(&self) -> bool {
        self.turns.load(Ordering::Relaxed) > self.changes.load(Ordering::Relaxed) + LEAD
    }

    /// Stands still if everybody is to, wherever this thread is, but in no call of the cache.
    fn stand(&self) {
        if !self.is_still.load(Ordering::Acquire) {
            return;
        }
        self.standing.fetch_add(1, Ordering::AcqRel);
        while self.is_still.load(Ordering::Acquire) && !self.is_over() {
            std::thread::yield_now();
        }
        self.standing.fetch_sub(1, Ordering::AcqRel);
    }

    /// Does something while all of these threads stand. False, and nothing is done, if the round ends before.
    fn while_all_stand(&self, threads: usize, act: impl FnOnce()) -> bool {
        self.is_still.store(true, Ordering::Release);
        let mut all = false;
        while !all && !self.is_over() {
            std::thread::yield_now();
            all = self.standing.load(Ordering::Acquire) == threads;
        }
        if all {
            act();
        }
        self.is_still.store(false, Ordering::Release);
        while self.standing.load(Ordering::Acquire) > 0 {
            std::thread::yield_now();
        }
        all
    }
}

/// xorshift64.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

/// For so many turns others may run. Where they are many, one turn is already a while, and the test isn't to last longer by it.
fn loses_its_cpu(turns: u64) {
    let from = Instant::now();
    for _ in 0..turns {
        std::thread::yield_now();
        if from.elapsed() > Duration::from_micros(100) {
            break;
        }
    }
}

/// 8 bytes ARM address, 8 bytes frame, 4 bytes of the frame's version, 4 bytes for how far the exit goes from the page's
/// start, `nop`s, `jmp`.
///
/// A region has, in place of the frame, [`REGION`] and how many pages it is of, and behind the `jmp` 8 bytes for each of them: which one it
/// is, its frame, and the version of that.
const STAMP: u32 = 27;
const REGION: u64 = 1 << 32;
/// Where the region's list begins.
const LIST: u32 = STAMP + 5;
/// Where the unit's word begins, for whoever asks: one of the `nop`s.
const NOPS: u32 = STAMP - 3;
/// What a word is said to be when somebody asks which ways are taken: `cbz x0` to itself.
const BRANCH: u32 = 0xb400_0000;

/// What a unit has behind that where they are of many sizes: a branch to an address in a register, of which this is the displacement,
/// its lookup, and four bytes that say how many follow, each by [`filling`].
const SITE: [u8; 12] = [0x90, 0x90, 0x90, JMP, 0, 0, 0, 0, INT3, INT3, INT3, INT3];
const FILLED: u32 = SITE.len() as u32 + 4;

/// The byte at `at` of what fills a unit up: of another unit, or moved by some bytes, there would be others.
fn filling(seed: u32, at: u32) -> u8 {
    let mixed = (seed ^ (at / 251)).wrapping_mul(0x9e37_79b1);
    (mixed >> 24) as u8 ^ at as u8
}

/// What the filling of a unit is made by: its first page's frame or how many it has, its version, and its word.
fn seed(from: u64, version: u32, word: u32) -> u32 {
    (from as u32 ^ (from >> 32) as u32).wrapping_mul(0x0100_0193) ^ (version << 8) ^ word
}

/// Has a unit take as much more.
fn fill(unit: &mut Unit, seed: u32, more: Option<u32>) {
    let Some(more) = more else {
        return;
    };
    let at = unit.code.len() as u32 + 4;
    unit.relocs.push(Reloc::Site { at });
    unit.code.extend(SITE);
    unit.code.extend(more.to_le_bytes());
    unit.code.extend((0..more).map(|at| filling(seed, at)));
}

fn row(host: u32, word: u32) -> Row {
    Row {
        host,
        word,
        len: 1,
        flags: FlagsAt::Saved,
        map: MapId::PLAN,
        commit: 0,
        enter: false,
    }
}

fn translate(word: u32, target: i64, from: u64, version: u32) -> Unit {
    let mut code = vec![0; 8];
    code.extend(from.to_le_bytes());
    code.extend(version.to_le_bytes());
    code.extend((target as i32).to_le_bytes());
    code.extend([0x90; 3]);
    code.extend([JMP, 0, 0, 0, 0]);
    Unit {
        code,
        used: core::iter::once(word..word + 1).collect(),
        entries: vec![EntryPoint { word, host: 0 }],
        side: vec![row(NOPS, word)],
        exits: vec![Exit {
            host: STAMP,
            target,
            stays: false,
        }],
        relocs: vec![Reloc::GuestPc {
            at: 0,
            add: i64::from(word) * 4,
        }],
        ..Unit::default()
    }
}

/// The units of some words one behind the other as one that is entered at each, as the file has those of a page. Nobody goes from one to the
/// next, so whoever is there finds what he would in a unit of its own.
fn together(units: &[Unit]) -> Unit {
    let mut all = Unit::default();
    for unit in units {
        let at = all.code.len() as u32;
        assert!(at.is_multiple_of(4), "the jumps' displacements");
        all.code.extend(&unit.code);
        let word = unit.used[0].start;
        match all.used.last_mut() {
            Some(last) => last.end = word + 1,
            None => all.used.push(word..word + 1),
        }
        all.entries.push(EntryPoint { word, host: at });
        all.side.extend(unit.side.iter().map(|row| Row {
            host: at + row.host,
            ..*row
        }));
        all.exits.extend(unit.exits.iter().map(|exit| Exit {
            host: at + exit.host,
            ..*exit
        }));
        all.relocs.push(Reloc::GuestPc {
            at,
            add: i64::from(word) * 4,
        });
    }
    all
}

/// A unit of the same word in all these pages, each of which is given with its frame and the version of that.
fn region(
    world: &World,
    word: u32,
    target: i64,
    pages: &[(u64, u64, u32)],
    more: Option<u32>,
) -> Image {
    const IN_PAGE: usize = PAGE as usize / 4;
    let mut unit = translate(word, target, REGION | pages.len() as u64, 0);
    let mut words = vec![0; pages.len() * IN_PAGE];
    for (n, &(page, frame, version)) in pages.iter().enumerate() {
        words[n * IN_PAGE..][..world.words as usize].fill(version);
        let its = (n * IN_PAGE) as u32 + word;
        if n > 0 {
            unit.used.push(its..its + 1);
        }
        unit.side.push(row(unit.code.len() as u32, its));
        unit.code.extend((page as u16).to_le_bytes());
        unit.code.extend((frame as u16).to_le_bytes());
        unit.code.extend(version.to_le_bytes());
    }
    fill(&mut unit, seed(REGION | pages.len() as u64, 0, word), more);
    Image::new(&unit, &words).unwrap()
}

/// How the pages are used.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// By one program.
    Bare,
    /// By several.
    Marked,
    /// By several, and there are regions.
    Regions,
}

/// How often the vCPUs did what.
#[derive(Clone, Copy, Debug, Default)]
struct Did {
    linked: u64,
    /// An exit.
    followed: u64,
    looked_up: u64,
    /// What a comparison found the same.
    kept: u64,
    /// A region, by what became of it: placed, refused as a page wasn't there or slept, and refused as one had changed.
    made: [u64; 3],
    /// Were in a region.
    ran: u64,
    /// Placed one where there was one before.
    replaced: u64,
    /// Came back to a unit by the return stack, and did so though it had not been quiet since an earlier turn.
    returned: u64,
    /// Had a unit or a region dropped that it was in.
    met: u64,
    /// Placed one of at least [`LARGE`] bytes, and had to make room, and how often again for the same unit at the most.
    large: u64,
    full: u64,
    again: u32,
    /// Asked for a guess of a branch, and got one.
    guessed: u64,
}

impl Did {
    fn add(&mut self, more: &Did) {
        self.linked += more.linked;
        self.followed += more.followed;
        self.looked_up += more.looked_up;
        self.kept += more.kept;
        self.made = core::array::from_fn(|what| self.made[what] + more.made[what]);
        self.ran += more.ran;
        self.replaced += more.replaced;
        self.returned += more.returned;
        self.met += more.met;
        self.large += more.large;
        self.full += more.full;
        self.again = self.again.max(more.again);
        self.guessed += more.guessed;
    }
}

struct Vcpu<'a> {
    cache: &'a Cache,
    guest: &'a Guest,
    marks: &'static MarkSet,
    at: At,
    number: usize,
    world: World,
    space: usize,
    /// The frames that a walk of its own has led to, by the page, in each space.
    found: [Vec<Vec<u16>>; SPACES],
    random: Random,
    /// The return stack: ARM addresses, and the code there. It asks for no mark, and is empty whenever the vCPU is quiet.
    returns: Vec<(u64, u64)>,
    /// The moment before it was last quiet.
    seen: Option<Moment>,
    did: Did,
}

impl Vcpu<'_> {
    fn is_marking(&self) -> bool {
        self.world.kind != Kind::Bare
    }

    fn quiet(&mut self) {
        self.returns.clear();
        self.seen = Some(self.cache.now());
        self.cache.quiet(self.number);
    }

    /// As the runtime does it between two units: what it has on its return stack stays good if nothing was dropped.
    fn settle(&mut self) {
        if self.seen != Some(self.cache.now()) {
            self.quiet();
        }
    }

    /// A walk to a page's frame.
    fn walk(&mut self, page: u64) -> u64 {
        let map = self.guest.maps[self.space][page as usize].load(Ordering::SeqCst);
        let (found, frame) = (&mut self.found[self.space][page as usize], map as u16);
        if !found.contains(&frame) {
            found.push(frame);
        }
        map & 0xffff
    }

    /// Whether it may run what it has found since it was quiet.
    fn go_in(&self) -> bool {
        self.cache.go_in(self.number);
        std::sync::atomic::fence(Ordering::SeqCst);
        self.cache.missed(self.number).is_none()
    }

    fn come_out(&self) {
        self.cache.come_out(self.number);
    }

    fn find(&mut self, key: &Key, word: u32, since: Moment) -> Option<Found> {
        let cache = self.cache;
        cache.find(self.number, key, word, since, |pages| {
            for page in pages {
                let is_there = memory(self.walk(page_of(page.key.va_page))) == page.key.frame;
                page.found = is_there.then_some(Mapping::PAGE);
            }
        })
    }

    fn random_pc(&mut self) -> u64 {
        // Of many pages some are needed more often than the others.
        let pages = self.world.pages;
        let of = if pages > 64 && self.random.below(2) == 0 {
            pages / 8
        } else {
            pages
        };
        va(self.random.below(of)) + self.random.below(self.world.words.into()) * 4
    }

    /// Where a unit of this page goes: mostly near by, if there are many, or hardly anybody would come to a link again.
    fn random_target(&mut self, page: u64) -> i64 {
        let pages = self.world.pages;
        let mut pc = self.random_pc();
        if pages > 64 && self.random.below(8) != 0 {
            pc = va((page + self.random.below(3)) % pages) + pc % PAGE;
        }
        pc.wrapping_sub(va(page)).cast_signed()
    }

    /// How much more than it needs a unit is to take.
    fn random_size(&mut self) -> Option<u32> {
        let Sizes::Many(shares) = self.world.sizes else {
            return None;
        };
        // So much a region needs with all its exits and gates.
        let most = LARGEST - 512;
        let ends = [1 << 10, 8 << 10, 32 << 10, most];
        let mut one = self.random.below(1000) as u32;
        let mut first = 0;
        for (share, end) in shares.into_iter().zip(ends) {
            if one < share {
                // Now and then the very largest, which leaves none of an area's pieces a byte.
                let is_most = end == most && self.random.below(4) == 0;
                let some = first + self.random.below(u64::from(end - first)) as u32;
                return Some(if is_most { most } else { some });
            }
            (one, first) = (one - share, end);
        }
        Some(0)
    }

    /// The bytes of the code of the unit at `host`, without the stubs, if there are units of many sizes.
    fn size(&self, host: u64) -> (u32, u32) {
        // SAFETY: as in `run`.
        let from = unsafe { ((host + 8) as *const u64).read_volatile() };
        let list = if from & REGION != 0 {
            from as u16 * 8
        } else {
            0
        };
        let begins = LIST + u32::from(list) + FILLED;
        // SAFETY: the same.
        let more = unsafe { ((host + u64::from(begins) - 4) as *const u32).read_unaligned() };
        (begins, more)
    }

    /// The unit at `host` is filled as it was made, as far as this looks.
    fn assert_filled(&mut self, host: u64, seed: u32) {
        let (begins, more) = self.size(host);
        assert!(more < LARGEST, "{more} bytes more at {host:x}");
        let mut look = |at: u32| {
            let its = host + u64::from(begins + at);
            // SAFETY: as in `run`.
            let is = unsafe { (its as *const u8).read_volatile() };
            assert_eq!(is, filling(seed, at), "byte {at} of {more} at {host:x}");
        };
        if more <= 64 {
            return (0..more).for_each(look);
        }
        (0..4).for_each(&mut look);
        (more - 4..more).for_each(&mut look);
        for _ in 0..8 {
            look(self.random.below(more.into()) as u32);
        }
    }

    /// As the runtime waits until all have let go of what made room.
    fn wait_for(&mut self, moment: Moment) {
        loop {
            self.quiet();
            if self.cache.passed(moment) || self.guest.is_over() {
                return;
            }
            self.guest.stand();
            std::thread::yield_now();
        }
    }

    /// Finds or makes the code of `pc`. It is quiet when it has to wait for room.
    fn get(&mut self, pc: u64) -> Found {
        let (page, word) = (page_of(pc), (pc % PAGE / 4) as u32);
        let mut tries = 0;
        loop {
            let since = self.cache.now();
            let frame = self.walk(page);
            let version = self.guest.bytes[frame as usize].load(Ordering::SeqCst);
            let words = vec![version; self.world.words as usize];
            let key = Key {
                frame: memory(frame),
                va_page: va(page),
                ctx: Ctx(0),
            };
            if let Some(found) = self.find(&key, word, since) {
                return found;
            }
            self.cache.compare(key.frame, since, &words);
            if let Some(found) = self.find(&key, word, since) {
                self.did.kept += 1;
                return found;
            }
            if self.random.below(4) == 0 {
                std::thread::yield_now();
            }
            let target = self.random_target(page);
            let more = self.random_size();
            let mut unit = translate(word, target, frame, version);
            if self.world.sizes == Sizes::One && self.random.below(2) == 0 {
                // From this word on, or from an earlier one.
                let first = self.random.below(u64::from(word) + 1) as u32;
                let all = (first..self.world.words).map(|word| {
                    let target = self.random_target(page);
                    translate(word, target, frame, version)
                });
                unit = together(&all.collect::<Vec<_>>());
            }
            fill(&mut unit, seed(frame, version, word), more);
            let unit = Image::new(&unit, &words).unwrap();
            match self.cache.place(key, since, None, &unit, &self.at) {
                Ok(_) => self.did.large += u64::from(more >= Some(LARGE)),
                Err(PlaceError::Overtaken | PlaceError::Later) => {}
                Err(PlaceError::Full(len)) => {
                    let moment = self.cache.make_room(&key, len, tries, &mut || false);
                    tries += 1;
                    self.did.full += 1;
                    self.did.again = self.did.again.max(tries);
                    assert!(
                        tries <= MOST_TRIES || self.guest.is_over(),
                        "others have the room each time"
                    );
                    self.wait_for(moment);
                }
                Err(error) => panic!("{error:?}"),
            }
        }
    }

    /// Makes a region that is entered at `pc`, of that page and some others. One of them may have no unit, sleep, or change meanwhile.
    fn make_region(&mut self, pc: u64) {
        let first = page_of(pc);
        let step = 1 + self.random.below((self.world.pages - 1).min(IN_REGION));
        // Mostly of a few.
        let count = 1 + self
            .random
            .below(IN_REGION)
            .min(self.random.below(IN_REGION));
        let mut those: Vec<u64> = Vec::new();
        for page in (0..count).map(|n| (first + n * step) % self.world.pages) {
            if !those.contains(&page) {
                those.push(page);
            }
        }
        // Whoever has one made has most often been in all of its pages, and has their marks.
        if self.random.below(8) != 0 {
            for page in &those {
                let _: Found = self.get(va(*page) + pc % PAGE);
            }
        }
        let since = self.cache.now();
        let its = |page| {
            let frame = self.walk(page);
            let version = self.guest.bytes[frame as usize].load(Ordering::SeqCst);
            (page, frame, version)
        };
        let pages: Vec<(u64, u64, u32)> = those.into_iter().map(its).collect();
        if self.random.below(4) == 0 {
            std::thread::yield_now();
        }
        let (target, more) = (self.random_target(first), self.random_size());
        let word = (pc % PAGE / 4) as u32;
        let image = region(&self.world, word, target, &pages, more);
        let key = |&(page, frame, _): &_| Key {
            frame: memory(frame),
            va_page: va(page),
            ctx: Ctx(0),
        };
        let keys: Vec<Key> = pages.iter().map(key).collect();
        let had = self.cache.has_region(&keys[0], (pc % PAGE / 4) as u32);
        let mut tries = 0;
        while tries < 4 {
            let became = match self.cache.place_region(&keys, since, &image, &self.at) {
                Ok(_) => {
                    self.did.large += u64::from(more >= Some(LARGE));
                    0
                }
                Err(PlaceError::Alone) => 1,
                Err(PlaceError::Overtaken) => 2,
                Err(PlaceError::Full(len)) => {
                    self.cache.make_room(&keys[0], len, tries, &mut || false);
                    self.quiet();
                    tries += 1;
                    continue;
                }
                Err(PlaceError::Later) => continue,
                Err(error) => panic!("{error:?}"),
            };
            self.did.made[became] += 1;
            self.did.replaced += u64::from(had && became == 0);
            return;
        }
    }

    /// Whether this vCPU, which is in the unit, may run what was made of a page: `floor` and `least` were certain before it looked.
    fn assert_may_run(&self, page: u64, frame: u64, version: u32, [floor, least]: [u64; 2]) {
        // Without the lock where it fails, or all others would fail at that.
        let is_now = {
            let frames = self.guest.frames[self.space][page as usize].lock();
            frames.unwrap()[floor as usize..].contains(&frame)
        };
        assert!(is_now, "an old mapping's code");
        let has_found = self.found[self.space][page as usize].contains(&(frame as u16));
        assert!(has_found || !self.is_marking(), "what others have found");
        assert!(u64::from(version) >= least, "old bytes' code");
    }

    /// The cache knows, without its lock, of what page and word the code is where this vCPU is.
    fn assert_origin(&self, host: u64, page: u64, frame: u64, word: u32) {
        // SAFETY: this vCPU is in the unit, and is quiet only later.
        let origin = unsafe { self.cache.origin(host) };
        let its = origin.map(|origin| (origin.key.frame, origin.pc));
        let pc = va(page) + u64::from(word) * 4;
        assert_eq!(its, Some((memory(frame), pc)), "at {host:x}");
    }

    /// The host takes the CPU away for so long that much goes meanwhile and its room is used again, and what this vCPU is in goes first,
    /// or falls asleep, and may be somebody's at another address next.
    /// By chance alone nobody is ever there: what makes room has slept for longest.
    fn stays(&mut self, host: u64) {
        // SAFETY: as in `run`.
        let origin = unsafe { self.cache.origin(host + u64::from(NOPS)) };
        if let Some(origin) = origin {
            if self.random.below(2) == 0 {
                self.did.met += u64::from(self.cache.met_unknown(&origin));
            } else {
                self.cache.drop_frame(origin.key.frame);
            }
        }
        let until = self.cache.now().0 + 10 + self.random.below(100);
        // Somebody may wait for this vCPU, and then nothing goes any more. On a full host one turn of the others is long.
        let from = Instant::now();
        while from.elapsed() < Duration::from_millis(10) {
            if self.cache.now().0 >= until || self.guest.is_over() {
                return;
            }
            self.guest.stand();
            std::thread::yield_now();
        }
    }

    /// Runs the unit at `host`, which must be the code of `pc`. Returns where its jump goes, by ARM
    /// address if that is known, and host address.
    fn run(&mut self, host: u64, pc: u64) -> u64 {
        if self.random.below(16) == 0 {
            // The host takes the CPU away for a while, with the unit's address in its hands.
            loses_its_cpu(8);
        }
        if self.world.sizes != Sizes::One && self.random.below(512) == 0 {
            self.stays(host);
        }
        self.guest.stand();
        // SAFETY: a unit's stamp. If the cache is right nobody writes it while this vCPU is here.
        let stamp = || unsafe { (host as *const (u64, u64, u32)).read_volatile() };
        let list = |n: u64| {
            let at = host + u64::from(LIST) + n * 8;
            // SAFETY: as the stamp, which says how many there are.
            let ([page, frame], version) =
                unsafe { (at as *const ([u16; 2], u32)).read_volatile() };
            (at, u64::from(page), u64::from(frame), version)
        };
        // What is certain by now, of what it was made from, and only then what it is.
        let certain = |page: u64, frame: u64| {
            let floor = self.guest.maps_settled[self.space][page as usize].load(Ordering::SeqCst);
            let least = self.guest.bytes_settled[frame as usize].load(Ordering::SeqCst);
            [floor, u64::from(least)]
        };
        let (_, from, _) = stamp();
        let is_region = from & REGION != 0;
        // The room of what went is filled with `int3`s, and this is what a vCPU sees that is still there.
        assert!(
            is_region || from < self.world.frames,
            "nothing's code: {from:x}"
        );
        let count = if is_region { from & 0xff } else { 0 };
        let settled: Vec<[u64; 2]> = if is_region {
            (0..count)
                .map(|n| list(n))
                .map(|(_, page, frame, _)| certain(page, frame))
                .collect()
        } else {
            vec![certain(page_of(pc), from)]
        };
        let (at, frame, version) = stamp();
        assert_eq!(frame, from, "written while a vCPU is there");
        assert_eq!(at, pc, "another unit's code");
        let (page, word) = (page_of(pc), (pc % PAGE / 4) as u32);
        if is_region {
            self.did.ran += 1;
        } else {
            self.assert_may_run(page, frame, version, settled[0]);
            self.assert_origin(host + u64::from(NOPS), page, frame, word);
        }
        for n in 0..count {
            let (at, other, frame, version) = list(n);
            assert_eq!(n == 0, other == page, "another region's pages");
            self.assert_may_run(other, frame, version, settled[n as usize]);
            self.assert_origin(at, other, frame, word);
        }
        if self.world.sizes != Sizes::One {
            let seed = seed(frame, if is_region { 0 } else { version }, word);
            self.assert_filled(host, seed);
        }
        #[cfg(feature = "checks")]
        if self.random.below(4) == 0 {
            let words = vec![version; self.world.words as usize];
            let looked = self.cache.look_over(host, &self.at, |_| &words);
            assert!(matches!(looked, Some((_, _, None))), "{looked:x?}");
            let turn = self.random.below(64) as usize;
            assert_eq!(self.cache.look_over_table(Ctx(0), turn), None);
        }
        let nop = host + u64::from(NOPS);
        // SAFETY: an instruction's first byte, which the cache writes with atomic stores.
        let byte = unsafe { &*(nop as *const AtomicU8) }.load(Ordering::Acquire);
        assert!(matches!(byte, 0x90 | INT3), "{byte:#x} is neither");
        // SAFETY: this vCPU is in the unit.
        let goes_on = byte != INT3 || unsafe { self.cache.pass(nop) };
        assert!(goes_on, "nobody put an int3 there");
        // SAFETY: the jump's displacement, which the cache writes with atomic stores.
        let distance = unsafe { &*((host + u64::from(STAMP) + 1) as *const AtomicU32) };
        let distance = distance.load(Ordering::Acquire).cast_signed();
        (host + u64::from(STAMP) + 5).wrapping_add_signed(distance.into())
    }

    /// This vCPU is in the unit at `host`. Now and then that is a call, which leaves the way back on the return stack, or the runtime has
    /// it dropped as it had to help. Where the vCPU goes if it is a return.
    fn call_or_return(&mut self, host: u64, pc: u64) -> Option<(u64, u64)> {
        // SAFETY: as in `run`.
        let is_region = unsafe { ((host + 8) as *const u64).read_volatile() } & REGION != 0;
        match self.random.below(64) {
            // A region has none of the pairs of the calls that it goes through.
            0..20 if !is_region => self.returns.push((pc, host)),
            20..40 => {
                let to = self.returns.pop()?;
                self.did.returned += 1;
                return Some(to);
            }
            40 => {
                // SAFETY: this vCPU is in the unit, and is quiet only later.
                let origin = unsafe { self.cache.origin(host + u64::from(NOPS)) };
                let has_gone = origin.is_some_and(|origin| self.cache.met_unknown(&origin));
                self.did.met += u64::from(has_gone);
            }
            _ => {}
        }
        None
    }

    /// This vCPU has left the unit at `host` by its branch to an address in a register, which is one of two.
    fn guess(&mut self, host: u64, pc: u64) -> Option<ExitId> {
        let (begins, more) = self.size(host);
        let stub = host + u64::from(begins + more + EXIT_LEN);
        let page = (page_of(pc) + 1 + self.random.below(2)) % self.world.pages;
        let to = va(page) + pc % PAGE;
        let site = SiteId(stub + u64::from(EXIT_CALL));
        let exit = self.cache.guess(site, to, &self.at);
        self.did.guessed += u64::from(exit.is_some());
        exit
    }

    /// The unit behind what is at `at`, if that is a gate in front of the code of `pc`. `None` if it is shut.
    fn pass(&self, at: u64, pc: u64) -> Option<u64> {
        // SAFETY: as below.
        if unsafe { (at as *const [u8; 3]).read_volatile() } == REGION_OPCODE {
            return self.pass_region(at, pc);
        }
        // SAFETY: a gate's bytes, or a unit's, all written before anything led here.
        let bytes = unsafe { (at as *const [u8; 13]).read_volatile() };
        let [
            0x80,
            0xbd,
            f0,
            f1,
            f2,
            f3,
            0,
            0x0f,
            jump @ (0x84 | 0x85),
            to @ ..,
        ] = bytes
        else {
            return Some(at);
        };
        let (behind, distance) = (at + 13, u32::from_le_bytes(to).cast_signed());
        let to = behind.wrapping_add_signed(distance.into());
        // One in front of a unit is open to what follows.
        let (open, shut) = if jump == 0x84 {
            (behind, to)
        } else {
            (to, behind)
        };
        let is_open = self.has_mark([f0, f1, f2, f3]);
        // SAFETY: the same.
        if unsafe { (shut as *const u8).read_volatile() } == 0x80 {
            // It is a region's, whose pages are all of one run, and leads to that of the page's own unit.
            return if is_open {
                Some(open)
            } else {
                self.pass(shut, pc)
            };
        }
        // SAFETY: the same.
        let its = unsafe { ((shut + 2) as *const u64).read_unaligned() };
        assert_eq!(its, pc, "a gate to elsewhere");
        is_open.then_some(open)
    }

    fn has_mark(&self, flag: [u8; 4]) -> bool {
        let number = u32::from_le_bytes(flag) - MARKED;
        self.marks[number as usize].load(Ordering::SeqCst) != 0
    }

    /// The same at a region's gate that asks for the marks of several runs.
    fn pass_region(&self, at: u64, pc: u64) -> Option<u64> {
        let (mut at, mut is_open) = (at + 1, true);
        loop {
            // SAFETY: the gate's bytes, all written before anything led here.
            let [_, _, flag @ ..] = unsafe { (at as *const [u8; 6]).read_volatile() };
            is_open &= self.has_mark(flag);
            at += 6;
            // SAFETY: the same.
            let [0x0f, 0x84, to @ ..] = (unsafe { (at as *const [u8; 6]).read_volatile() }) else {
                continue;
            };
            let behind = at + 6;
            if is_open {
                return Some(behind);
            }
            return self.pass(
                behind.wrapping_add_signed(i32::from_le_bytes(to).into()),
                pc,
            );
        }
    }

    fn go(&mut self) -> Did {
        let mut last = va(0);
        while !self.guest.is_over() {
            self.guest.stand();
            if self.guest.is_ahead() {
                // Nobody waits for it meanwhile, so the changes catch up at once.
                self.returns.clear();
                self.seen = None;
                self.cache.away(self.number);
                std::thread::yield_now();
                continue;
            }
            // Every other turn goes on where the last one began, as what a vCPU has found is mostly gone by the time that it comes
            // to the same place by chance.
            let goes_on = self.random.below(2) == 0;
            if self.is_marking() && !goes_on {
                self.space = self.random.below(SPACES as u64) as usize;
            }
            if goes_on && self.world.kind == Kind::Regions && self.seen.is_some() {
                self.settle();
            } else {
                self.quiet();
                self.cache.go_to(self.number, id(self.space));
                self.quiet();
            }
            if self.random.below(16) == 0 {
                // A `TLBI` of its own, for the program or for all.
                let all = SpaceId::own(0, 0)..=SpaceId::GLOBAL;
                let its = id(self.space);
                let spaces = [its..=its, all][self.random.below(2) as usize].clone();
                // What one for a range takes may all come back at the next gate.
                let ranges = [0..=u64::MAX, 0..=va(self.world.pages)];
                let range = ranges[self.random.below(2) as usize].clone();
                self.cache.forget(Some(self.number), spaces, range);
                // Its own code asks for no mark.
                self.quiet();
            }
            if self.random.below(64) == 0 {
                self.cache.drop_table(Ctx(0));
                self.quiet();
            }
            let mut pc = if goes_on { last } else { self.random_pc() };
            last = pc;
            if self.world.kind == Kind::Regions && self.random.below(8) == 0 {
                // It is entered where this vCPU goes next.
                self.make_region(pc);
                self.settle();
            }
            let Some(table) = self.cache.table(Ctx(0)) else {
                self.cache.drop_table(Ctx(0));
                self.quiet();
                std::thread::yield_now();
                continue;
            };
            // Only now: while the memory of tables waits for a vCPU that has lost its CPU, others come by here thousands of times.
            self.guest.turns.fetch_add(1, Ordering::Relaxed);
            if self.random.below(4) == 0 {
                // The host takes the CPU away for a while, with a table that is not to become another space's.
                loses_its_cpu(self.random.below(32));
            }
            // As translated code does, or as the runtime does for it.
            let by_itself = self.random.below(2) == 0;
            let known = if by_itself {
                let entry = (table.at + (pc << 2 & table.mask)) as *mut Entry;
                // SAFETY: inside the table by its mask.
                let entry = unsafe { load_16(NonNull::new(entry).unwrap()) };
                (entry.pc == pc).then_some(entry.host)
            } else {
                self.cache.look_up(table, pc)
            };
            let mut host = match known.and_then(|at| self.pass(at, pc)) {
                Some(host) => {
                    self.did.looked_up += 1;
                    host
                }
                None => {
                    // SAFETY: it was quiet at the start of the turn, and will be at the next.
                    let known = unsafe { self.cache.follow_in(self.number, table, pc) };
                    let found = known.unwrap_or_else(|| {
                        let found = self.get(pc);
                        self.cache.enter(table, found);
                        found
                    });
                    found.host
                }
            };
            let mut inside = false;
            for _ in 0..self.random.below(12) {
                while !inside {
                    inside = self.go_in();
                    if !inside {
                        self.come_out();
                        self.quiet();
                        host = self.get(pc).host;
                    }
                }
                let next = self.run(host, pc);
                if self.world.kind == Kind::Regions
                    && let Some((to, at)) = self.call_or_return(host, pc)
                {
                    (pc, host) = (to, at);
                    continue;
                }
                let many = self.world.sizes != Sizes::One;
                let asked = if many && self.random.below(8) == 0 {
                    self.come_out();
                    inside = false;
                    let Some(exit) = self.guess(host, pc) else {
                        continue;
                    };
                    Some(exit)
                } else {
                    None
                };
                // SAFETY: a stub's bytes, written before the unit could be found, or a unit's.
                let stub = unsafe { (next as *const u8).read_volatile() };
                // No unit begins with such an address.
                if stub == CALL || asked.is_some() {
                    self.come_out();
                    inside = false;
                    let most = if many { self.size(host) } else { (0, 160) };
                    let is_its = next.wrapping_sub(host) < u64::from(most.0 + most.1 + 160);
                    assert!(is_its || asked.is_some(), "another unit's stub");
                    let exit = asked.unwrap_or(ExitId(next + 5));
                    // SAFETY: it read the exit from the unit it is in.
                    let (to, awake) = unsafe { self.cache.follow(self.number, exit) }.unwrap();
                    pc = to;
                    if let Some(to) = awake {
                        self.did.followed += 1;
                        host = to.host;
                        continue;
                    }
                    let page = page_of(pc);
                    if page >= self.world.pages
                        || pc % PAGE >= u64::from(self.world.words) * 4
                        || pc - pc % PAGE != va(page)
                    {
                        // The unit was made for another address.
                        break;
                    }
                    let since = self.cache.now();
                    let key = Key {
                        frame: memory(self.walk(page)),
                        va_page: pc & !(PAGE - 1),
                        ctx: Ctx(0),
                    };
                    // Making it might be quiet, after which the exit has no meaning.
                    match self.find(&key, (pc % PAGE / 4) as u32, since) {
                        Some(to) => {
                            self.did.linked += u64::from(self.cache.link(exit, to));
                            host = to.host;
                        }
                        None => host = self.get(pc).host,
                    }
                } else {
                    // The jump goes to a unit, or a gate: take its word for the address, and hold it to that.
                    // SAFETY: a unit's stamp, as in `run`.
                    let goes = unsafe { ((host + 20) as *const i32).read_volatile() };
                    pc = (pc & !(PAGE - 1)).wrapping_add_signed(goes.into());
                    let Some(next) = self.pass(next, pc) else {
                        break;
                    };
                    // SAFETY: the same.
                    let there = unsafe { (next as *const u64).read_volatile() };
                    assert_eq!(there, pc, "a link that goes elsewhere");
                    assert!(
                        page_of(pc) < self.world.pages
                            && pc % PAGE < u64::from(self.world.words) * 4,
                        "no unit"
                    );
                    host = next;
                }
            }
            self.come_out();
        }
        self.cache.away(self.number);
        self.did
    }
}

/// Changes bytes and mappings the way the guest's kernel does: write, drop, wait for the `dsb`.
/// It keeps to the vCPUs' pace, one change for each turn, as long as they run.
fn change(cache: &Cache, guest: &Guest) {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let world = guest.world;
    let finish = |moment| {
        while !cache.let_go(moment) {
            guest.stand();
            std::thread::yield_now();
        }
    };
    let mut done = 0;
    while !guest.is_over() {
        guest.stand();
        guest.changes.store(done, Ordering::Relaxed);
        if done > guest.turns.load(Ordering::Relaxed) {
            std::thread::yield_now();
            continue;
        }
        done += 1;
        if random.below(2) == 0 {
            let frame = random.below(world.frames) as usize;
            // Every other time the same bytes are written again.
            let new = random.below(2) as u32;
            let version = guest.bytes[frame].fetch_add(new, Ordering::SeqCst) + new;
            let now = |at: u64| guest.bytes[(at / PAGE) as usize].load(Ordering::SeqCst);
            // One goes through all that there is.
            let how = random.below(4.max(world.pages / 32));
            if how == 0 {
                // The whole line that has the words.
                let line = Lines::of(memory(frame as u64));
                finish(cache.drop_lines(&line, |at, to| {
                    to.fill(now(at));
                    true
                }));
            } else if how == 1 {
                finish(cache.drop_changed(|key, _, to| {
                    to.fill(now(key.frame));
                    true
                }));
            } else {
                finish(cache.drop_frame(memory(frame as u64)));
            }
            guest.bytes_settled[frame].store(version, Ordering::SeqCst);
        } else {
            let space = random.below(SPACES as u64) as usize;
            let page = random.below(world.pages);
            let map = &guest.maps[space][page as usize];
            let generation = (map.load(Ordering::SeqCst) >> 16) + 1;
            // Mostly what others have there as well, or one that is somewhere else.
            let frame = [page, page, random.below(world.frames)][random.below(3) as usize];
            let frames = &guest.frames[space][page as usize];
            frames.lock().unwrap().push(frame);
            map.store(mapping(generation, frame), Ordering::SeqCst);
            let at = va(page)..=va(page) + 3;
            // As a kernel does it, which knows the ASID only.
            let asid = SpaceId::all_of(asid(space));
            finish(match random.below(8) {
                0 => cache.forget(None, asid, 0..=u64::MAX),
                1 => cache.unmark(None, at),
                2 => cache.unmark(None, 0..=u64::MAX),
                3 => cache.forget(None, id(space)..=id(space), 0..=u64::MAX),
                _ => cache.unmark(Some(&asid), at),
            });
            let settled = &guest.maps_settled[space][page as usize];
            settled.store(generation, Ordering::SeqCst);
        }
    }
}

#[test]
fn no_vcpu_runs_what_was_dropped() {
    run(&BARE);
}

#[test]
fn no_vcpu_runs_what_was_dropped_where_each_has_marks() {
    run(&MARKED_PAGES);
}

#[test]
fn no_vcpu_runs_a_region_one_of_whose_pages_was_dropped() {
    run(&REGIONS);
}

#[test]
fn no_vcpu_runs_what_made_room_for_units_of_all_sizes() {
    run(&CROWDED);
}

#[test]
fn no_vcpu_runs_what_made_room_where_thousands_of_pages_are_in_the_way() {
    run(&LONG_FULL);
}

/// Rounds until enough has happened that a fault would have shown. One is mostly enough. Where other work has the host's CPUs, the threads
/// take turns in long pieces, and less of one's work falls into another's.
fn run(world: &World) {
    let kind = world.kind;
    const ROUNDS: u64 = 10;
    let (mut did, mut taken_over, mut passed, mut stood, mut gone) = (Did::default(), 0, 0, 0, 0);
    for number in 0..ROUNDS {
        let (more, [taken, stops, stands, went]) = round(world, number);
        did.add(&more);
        taken_over += taken;
        passed += stops;
        stood += stands;
        gone += went;
        // Each is a third of what it usually is, or less. Without marks a page is taken over only in the short time that it is
        // asleep, which is chance.
        if did.linked > 2_000
            && did.followed > 4_000
            && did.looked_up > 30
            && did.kept > 100
            && passed > 200
            && (kind == Kind::Bare || taken_over > 200)
            && (kind != Kind::Regions
                || did.ran > 150 && did.replaced > 20 && did.returned > 1_000 && did.met > 100)
            && stood > 5
            && (world.sizes == Sizes::One || did.large > 100 && gone > 500 && did.guessed > 100)
        {
            std::println!(
                "{did:?}, {taken_over} pages taken over, {passed} stops passed, {stood} times all stood, {gone} units made room"
            );
            return;
        }
    }
    panic!(
        "too little happened in {ROUNDS} rounds: {did:?}, {taken_over} pages were taken over, {passed} stops passed, {stood} times all stood, {gone} units made room"
    );
}

/// Ends the round for all threads if its own fails: the others would wait for the turns that it had to take.
struct Ends<'a>(&'a AtomicBool);

impl Drop for Ends<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}

/// All of the area can be used again: nothing of it is lost, or kept for somebody who never comes.
fn assert_all_can_be_had(cache: &Cache, world: &World, addresses: &At) {
    let key = Key {
        frame: memory(world.frames),
        va_page: va(world.pages),
        ctx: Ctx(0),
    };
    let mut unit = translate(0, 0, world.frames, 0);
    // The rest is for its stubs and gates.
    let all = world.code as u32 - 512;
    fill(&mut unit, seed(world.frames, 0, 0), Some(all));
    let unit = Image::new(&unit, &vec![0; world.words as usize]).unwrap();
    let mut tries = 0;
    while tries < MOST_TRIES {
        cache.quiet(0);
        match cache.place(key, cache.now(), None, &unit, addresses) {
            Ok(_) => return cache.away(0),
            // What waits goes a little at a time, and there is only so much of it.
            Err(PlaceError::Later) => {}
            Err(PlaceError::Full(len)) => {
                cache.make_room(&key, len, tries, &mut || false);
                tries += 1;
            }
            Err(error) => panic!("{error:?}"),
        }
    }
    panic!("no unit can have all of the area any more");
}

/// What the vCPUs did, the pages taken over, the stops that they came to, and how often everybody stood still.
fn round(world: &World, number: u64) -> (Did, [u64; 4]) {
    let is_marking = world.kind != Kind::Bare;
    let seeds = number << 16;
    let tables = TABLES * world.entries as usize * size_of::<Entry>();
    let [user, kernel] = levels(world.code, tables);
    let link = user.code.run(0);
    // There may be fewer CPUs than threads. One that only spins keeps the CPU from whoever has the lock.
    let cache = Cache::new_for(
        user,
        kernel,
        world.vcpus,
        world.entries,
        Waits {
            name: || Waits::ANYBODY,
            pause: |_| std::thread::yield_now(),
            ..Waits::SPINNING
        },
    );
    let mut cache = cache.taking(world.notes);
    let marks: Vec<_> = (0..world.vcpus).map(|_| marks()).collect();
    if is_marking {
        cache = cache.marking(marks.clone().into());
    }
    let guest = Guest::new(*world);
    std::thread::scope(|scope| {
        let vcpus = (0..world.vcpus).map(|number| {
            let (cache, guest, marks) = (&cache, &guest, marks[number]);
            scope.spawn(move || {
                let random = Random(seeds + number as u64 + 1);
                let at = At(link);
                let mut vcpu = Vcpu {
                    cache,
                    guest,
                    marks,
                    at,
                    number,
                    world: *world,
                    space: 0,
                    found: core::array::from_fn(|_| vec![Vec::new(); world.pages as usize]),
                    random,
                    returns: Vec::new(),
                    seen: None,
                    did: Did::default(),
                };
                // A failed vCPU must not leave the others waiting for its `quiet`.
                let went = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| vcpu.go()));
                cache.come_out(number);
                cache.away(number);
                if went.is_err() {
                    guest.stop.store(true, Ordering::Relaxed);
                }
                went
            })
        });
        let vcpus: Vec<_> = vcpus.collect();
        // Others drop the same at once, for no reason. They keep to the vCPUs' pace: where those have few CPUs, nothing
        // would stay in a table long enough to be found there.
        for seed in 1..=2 {
            let (cache, guest) = (&cache, &guest);
            scope.spawn(move || {
                let _ends = Ends(&guest.stop);
                let mut random = Random((seeds + seed) << 32);
                let mut next = 0;
                while !guest.is_over() {
                    guest.stand();
                    let turns = guest.turns.load(Ordering::Relaxed);
                    if turns < next {
                        std::thread::yield_now();
                        continue;
                    }
                    next = turns + PACE;
                    let _: Moment = match random.below(4) {
                        0 => cache.drop_frame(memory(random.below(world.frames))),
                        n => cache.forget(None, SpaceId::all_of((n % 2) as u16), 0..=u64::MAX),
                    };
                    std::thread::yield_now();
                }
            });
        }
        // And one looks which ways are taken.
        let (looks, seen) = (&cache, &guest);
        scope.spawn(move || {
            let _ends = Ends(&seen.stop);
            let (mut last, mut turns) = (None, 0);
            let words = vec![BRANCH; world.words as usize];
            while !seen.is_over() {
                seen.stand();
                last = looks.next_page(last.as_ref());
                if let Some(key) = &last {
                    looks.go_by(key, &mut || ());
                    looks.stop_at_ways(key, &words, [&Words::NONE; 2], &mut || ());
                }
                turns += 1;
                if turns > seen.turns.load(Ordering::Relaxed) {
                    std::thread::yield_now();
                }
            }
        });
        // And one has everybody stand still, wherever they are, and compares the books with what there is.
        let stands = {
            let (cache, guest) = (&cache, &guest);
            // The two, the one that looks, and the one that changes.
            let threads = world.vcpus + 4;
            scope.spawn(move || {
                let _ends = Ends(&guest.stop);
                let (mut random, mut stood) = (Random((seeds + 3) << 32), 0);
                while !guest.is_over() {
                    let next = world.turns / world.stands * (stood + 1);
                    if guest.turns.load(Ordering::Relaxed) < next {
                        std::thread::yield_now();
                        continue;
                    }
                    let did = guest.while_all_stand(threads, || {
                        cache.assert_books(&At(link));
                        // Nobody of those who stand in code may lose it by that, and none of the books their sense.
                        if random.below(2) == 0 {
                            let len = [0, 1 << 10, 40 << 10, LARGEST][random.below(4) as usize];
                            // For a page that never comes for it.
                            let page = random.below(world.pages);
                            let key = Key {
                                frame: memory(world.frames),
                                va_page: va(page),
                                ctx: Ctx(0),
                            };
                            cache.make_room(&key, len, random.below(4) as u32, &mut || false);
                            cache.assert_books(&At(link));
                        }
                        cache.free();
                        cache.assert_books(&At(link));
                    });
                    stood += u64::from(did);
                }
                stood
            })
        };
        {
            let _ends = Ends(&guest.stop);
            change(&cache, &guest);
        }
        let mut all = Did::default();
        for vcpu in vcpus {
            all.add(&vcpu.join().unwrap().unwrap());
        }
        // Nobody is anywhere any more, so all that went comes free.
        cache.free();
        cache.assert_books(&At(link));
        assert_eq!(cache.waits_to_be_freed(), 0, "bytes of units that went");
        if world.sizes != Sizes::One {
            assert_all_can_be_had(&cache, world, &At(link));
            cache.assert_books(&At(link));
        }
        let stood = stands.join().unwrap();
        let tally = cache.tally();
        (
            all,
            [
                tally.taken_over,
                cache.stops_passed() as u64,
                stood,
                tally.gone_for_code,
            ],
        )
    })
}
