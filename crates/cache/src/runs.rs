//! Which vCPU may enter which page of code, for all pages that have been let in: those that are awake.
//!
//! **A run** is some of the pages that one last-level table leads to, for one context. Every page is of one run, which has
//! one [mark](crate::marks) for them all, so that a jump from one to another needs no gate. **A vCPU has the mark if, in the
//! space it is in, it has found every page of the run by walks of its own, since the last `TLBI` for each.** The kernel's pages
//! are one run for each half of the addresses, as every vCPU has them all and they hardly ever change.
//!
//! So a page that comes to a run takes the marks of the others, and a `TLBI` for one page those of all. A log says which
//! pages are to be looked at again. A vCPU without the mark reads what is new there, mostly one page, and has the mark
//! again. **How far it has read is a second mark**: it says that every page before that stands. A `TLBI` for a whole space
//! takes both, so the vCPU looks at every page.
//!
//! **What a vCPU has found is kept for each space it was in.** Only the marks of the space it is in now are where gates
//! read them, beside those of the kernel's code, which is the same in every space. [`Cache::go_to`] puts others there.
//!
//! **What a vCPU has found by global mappings it has found for all programs**, as its TLB would have it until a `TLBI`. macOS has
//! its libraries so. A run of such pages has one mark for a vCPU, in [`SpaceId::COMMON`], and a page that a walk finds for one
//! ASID alone is none of them.
//!
//! **Programs may have the same page beside others that differ.** Who asks for it finds that some of the run's pages
//! aren't theirs. These leave together, for a run of their own. So in the end a run is what always goes together.
//!
//! **A vCPU that did a `TLBI` of all for itself has its runs back** by comparing what its tables say with what they said of the pages last
//! ([`Says`]). A table that nobody has written since isn't read for that: [`OfTable::is_same`].
//!
//! **Asking for a mark is a hot path**, and takes no lock that is one for all: each run has one, and what each vCPU has found
//! another. ARM's tables are walked with neither held. So there is a second look before the mark: if something came to the
//! log meanwhile, or the vCPU was made to forget, what was walked is not enough. Locks are taken in this order: the
//! cache's, a run's, a vCPU's, and of the last two one of each at a time, but where a run is split. Which run a page is of, and which runs there are,
//! changes under the cache's lock.

use alloc::boxed::Box;
use alloc::collections::btree_map::Entry;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::{Bound, Range, RangeInclusive};
use core::sync::atomic::{AtomicU64, Ordering};

use unit::{Ctx, SpaceId};

use crate::links::Link;
use crate::lock::{Guard, Lock, Waits};
use crate::marks::{MARKS, Marks, Numbers};
use crate::moments::{Dropped, Moments};
use crate::orders::{self, room, step};
use crate::parts::{PART, Wider, is_wide};
use crate::placed::Chunked;
use crate::x86::ask_for;
use crate::{
    Block, Cache, Front, Gate, Inner, Key, Moment, NONE, PAGE, Retired, Start, around, level,
    slots_of,
};

/// How many pages back a vCPU can read. One that is further behind looks at the whole run.
const LOG: usize = 32;

/// A program's run has no more pages, as each may have to be looked at in one go. Pages of 4 KiB would come to 8,192.
const MOST_PAGES: usize = 1024;

/// The kernel's may have so many: its code goes nowhere, and so all links in it go straight.
const MOST_OF_KERNEL: usize = 1 << 16;

/// How many pages a run has at most.
const fn most_pages(whose: Whose) -> usize {
    if whose.0.has(Ctx::EL1) {
        MOST_OF_KERNEL
    } else {
        MOST_PAGES
    }
}

/// Lists of pages are made in pieces of so many, up to 72 KiB, as the monitor's heap may have no larger one.
const PIECE: usize = 1024;

/// If a vCPU's tables lead to none of so many pages beside the one that it asks for, it looks at no more of the run.
const FEW: usize = 16;

/// The order model's runs are small, and are to go both ways.
fn few() -> usize {
    orders::few(FEW).min(FEW)
}

/// How many runs are looked at for one that a page can come to, of those that the vCPU has, and of the others. A table has twice as
/// many pages of 16 KiB as a full run, so most of its runs have room.
const LOOKED_AT: usize = 8;

/// Where a run is looked for by the tables that lack its pages, or that don't, so many are asked, the newest first. All that takes
/// the cache's lock and each run's own. A place has fewer, unless many programs have libraries of their own there.
const SEARCHED: usize = 16;

/// No mapping has more address bits.
const WIDEST: u8 = 48;

/// Up to so many pages of code a `TLBI` for a range looks at. If there are more at these addresses, whosever they are, it goes by
/// the runs that its programs have found.
const FEW_PAGES: usize = 64;

/// A `TLBI` for more bytes than this is mostly one of those by which a program that ends gives its addresses back, or that has a vCPU
/// go to other libraries. macOS sends 36 for an end, 24 of them for as much of the libraries. What all programs have in common is as
/// it was then, but each vCPU has to look, and it looks at much [at once](Runs::give_back) once it has forgotten it. For
/// [fewer pages](FEW) it would look at those alone, but not for more.
const MUCH: u64 = FEW as u64 * PAGE;

/// How many sets a run has at least before those are left out that have forgotten its mark. The order model's guests are few.
const MANY: usize = if cfg!(feature = "orders") { 1 } else { 64 };

/// So many runs a vCPU gets back by one look at its tables. A `dsb` of another vCPU may wait for that, so for some microseconds.
const TOGETHER: usize = 64;

/// So many looks give a run back that nobody has asked for since. Where a guest is short of memory, macOS takes entries of pages away and
/// programs have them again one by one: that parts runs, and after some minutes a vCPU knows 2,000, of which it uses few. To look at one
/// for nothing takes 0.1 to 0.5 us, and to be asked for it at a gate 4 to 11: with eight chances neither costs much more than the other.
pub(crate) const CHANCES: usize = 8;

/// A run that is asked for in the first [`CHANCES`] looks that pass it by gets twice as many as the last time, up to so many.
pub(crate) const MOST_CHANCES: usize = 128;

/// In how many looks a run is [given back](Runs::give_back), if nobody asks for it. Whoever has it back uses it by its mark, which tells
/// nobody. So one that is used all the time is passed by as well. What tells is how soon it is asked for then: if that takes more than
/// [`CHANCES`] looks, it has cost more to give it back than a gate does. A look that finds other tables in place counts as any other.
#[derive(Clone, Copy)]
struct Chances {
    left: u8,
    /// So many it got.
    of: u8,
    /// How many looks have passed it by since.
    passed: u8,
}

impl Chances {
    /// [`CHANCES`], or fewer where a test asks for that.
    fn new() -> Chances {
        let of = orders::few(CHANCES) as u8;
        Chances {
            left: of,
            of,
            passed: 0,
        }
    }

    /// Whether the next look is to give it back.
    fn next(&mut self) -> bool {
        let left = self.left.checked_sub(1);
        if left.is_none() {
            self.passed = self.passed.saturating_add(1);
        }
        self.left = left.unwrap_or(0);
        left.is_some()
    }

    /// Whether more looks have passed it by than tell anything. No look needs to see it any more, until somebody asks for it.
    fn is_over(self) -> bool {
        usize::from(self.passed) > orders::few(CHANCES)
    }

    /// Somebody has asked for it.
    fn asked(self) -> Chances {
        let of = match self.passed {
            0 => self.of,
            _ if !self.is_over() => self
                .of
                .saturating_mul(2)
                .min(orders::few(MOST_CHANCES) as u8),
            _ => return Chances::new(),
        };
        Chances {
            left: of,
            of,
            passed: 0,
        }
    }
}

/// How often a vCPU walks to a run's pages without a lock, before it keeps others from changing it meanwhile.
const TRIES: usize = 3;

/// So many tables of the last level a run has the word of: most programs that have the same code by the same addresses have it by the
/// same table.
const TABLES: usize = 2;

/// So many times round a page goes to runs that others have, before it gets one of its own.
const ROUNDS: usize = 16;

/// So many tables that lack its pages a run knows of.
const LACKED: usize = 4;

/// The bits of an address that one table of the last level is for: 32 MiB, as it is with pages of 16 KiB.
const TABLE: u32 = PART;

/// The addresses of one last-level table, by their number.
const fn part(va: u64) -> u64 {
    va >> TABLE
}

/// What a run can have pages of: a context, the addresses of one last-level table by their [`part`], or for EL1 a half of all
/// addresses, and whether its marks are for every program.
type Whose = (Ctx, u64, bool);

/// The first part of the high half of all addresses. That of the low half is 0.
const HIGH: u64 = part(1 << 63);

/// Which addresses a run has that has this page.
fn addresses(key: &Key) -> u64 {
    let part = part(key.va_page);
    if key.ctx.has(Ctx::EL1) {
        part & HIGH
    } else {
        part
    }
}

/// The halves that have some of these parts, but none that is itself one of them: beside those, where EL1's runs may have pages
/// there.
fn halves(parts: &RangeInclusive<u64>) -> impl Iterator<Item = u64> + Clone {
    let has_some = |half: u64| *parts.start() < half + HIGH && half <= *parts.end();
    let has_some = [0, HIGH].map(|half| has_some(half) && !parts.contains(&half));
    let halves = [0, HIGH].into_iter().zip(has_some);
    halves
        .filter(|(_, has_some)| *has_some)
        .map(|(half, _)| half)
}

/// Whether they are more than [`MUCH`].
fn are_many(va: &RangeInclusive<u64>) -> bool {
    va.end() - va.start() >= orders::few(MUCH as usize) as u64
}

/// The tables of the last level whose runs are forgotten at a `TLBI` for these addresses, if those are the runs that all programs have in
/// common, by their [`part`]: all that have one of the addresses if these are many.
fn forgotten_parts(va: &RangeInclusive<u64>) -> Range<u64> {
    let first = part(*va.start());
    first..if are_many(va) {
        part(*va.end()) + 1
    } else {
        first
    }
}

/// What a vCPU has found in a space.
type Set = (usize, SpaceId);

/// A run among those: its addresses, by which a `TLBI` names it, and its number.
type Its = (u64, u32);

/// Every run by its number, which is that of its mark, and what each vCPU has found.
pub(crate) struct Runs {
    pub(crate) marks: Marks,
    all: Chunked<Lock<Run>>,
    vcpus: Box<[Lock<Vcpu>]>,
    /// How often a `TLBI` for a page took marks.
    pub(crate) unmarked: AtomicU64,
    /// How often the vCPU of such a `TLBI` had the mark and lost it as its tables led elsewhere, and how often it kept it.
    pub(crate) looked: [AtomicU64; 2],
    /// As [`Tally::named`](crate::Tally::named).
    pub(crate) named: [AtomicU64; 2],
    /// As [`Tally::aged`](crate::Tally::aged).
    pub(crate) aged: [AtomicU64; 2],
    /// How often it was noted of a run that somebody has found a page by a larger mapping than all before, or by the first global
    /// one. Who had walked to it before must not take that for its own note: a `TLBI` in between may have been for the mapping, by an
    /// address or an ASID that said nothing of the page then, so that nobody was told.
    noted: AtomicU64,
    /// Which vCPUs go by a mapping of more than a table.
    pub(crate) wider: Wider,
    /// How many `TLBI`s have begun, of all vCPUs.
    #[cfg(feature = "checks")]
    tlbis: AtomicU64,
}

/// Which runs there are. The cache's lock is held for it.
pub(crate) struct Names {
    pub(crate) runs: Arc<Runs>,
    numbers: Numbers,
    at: BTreeMap<Whose, Vec<u32>>,
    /// A `TLBI` may be for these whatever ASID it names, by their addresses: those that EL0 has found by global mappings.
    common: BTreeSet<(u64, u32)>,
    /// And these: EL1's, and a program's own with such a page among them.
    mixed: BTreeSet<(u64, u32)>,
    /// How many there are.
    count: usize,
    bytes: usize,
    /// How often pages left a run for another.
    pub(crate) split: [u64; 2],
    /// How many of them came to a run that had some already.
    followed: u64,
}

struct Run {
    whose: Whose,
    /// And by which mapping some space has the page, or had: the largest, and a global one if any was.
    pages: Pages,
    /// The pages to look at again, and whether a `TLBI` is why.
    log: VecDeque<(Key, bool)>,
    /// The place of the first that is still in the log. Of a new run it is behind every place that the number had.
    first: u64,
    /// Up to where somebody has read, or reads to walk to these pages just now.
    read: u64,
    /// The sets that have the mark, and some that have forgotten it.
    held: BTreeSet<Set>,
    /// With so many of them it is time to [leave out](Runs::sweep) those that have forgotten it: every process that ran the
    /// code of a common program has been one.
    many: usize,
    /// When a mark was last taken from a vCPU that was in the space: until all were quiet since then, one that has none may
    /// still be in the run. Of a set in `held` that has forgotten it, [`Vcpu::lost`] says so.
    left: Moment,
    /// What the last [tables](TABLES) of the last level said when somebody's walks led to all pages by one, and the end of the log then.
    /// As long as the log ends there, a vCPU whose tables say the same has the mark without a look at each page.
    says: Vec<(u64, Arc<Says>)>,
    /// A page that is on its way to another run, which has it as well: a `TLBI` for it is for both.
    leaves: Option<Key>,
    /// How many have come from another run since this one was made.
    followed: u64,
    /// The tables that its pages were not found by.
    lacked: Lacked,
}

/// Some tables of the last level, by their addresses: the ones by which a vCPU has not found the pages of a run when it looked
/// last. The one that was seen last comes last.
///
/// Pages that some program lacks leave the run of those that it has. If each such group had a run of its own there would be ever more of
/// them, as entries come and go. So they come to the run whose pages the same tables lack, and those of a place differ by that.
#[derive(Clone, Copy)]
struct Lacked([u64; LACKED]);

impl Lacked {
    const NONE: Lacked = Lacked([u64::MAX; LACKED]);

    fn has(&self, table: u64) -> bool {
        self.0.contains(&table)
    }

    /// Whether these are the same, seen in whatever order.
    fn is_as(&self, other: &Lacked) -> bool {
        let all_in = |of: &Lacked, its: &Lacked| of.0.iter().all(|&table| its.has(table));
        all_in(self, other) && all_in(other, self)
    }

    /// With this table or without it. Of too many the one goes that was seen first, maybe of a program that has ended: if not, runs are
    /// parted again for its sake.
    fn but(mut self, table: u64, lacks: bool) -> Lacked {
        if let Some(at) = self.0.iter().position(|&its| its == table) {
            self.0[..=at].rotate_right(1);
            self.0[0] = u64::MAX;
        }
        if lacks {
            self.0.rotate_left(1);
            self.0[LACKED - 1] = table;
        }
        self
    }
}

/// By address and frame, so in the order of the entries in ARM's table. In small pieces of memory.
struct Pages {
    ctx: Ctx,
    /// And whether a `TLBI` was for it since it came, which the log may have forgotten.
    all: BTreeMap<(u64, u64), (Mapping, bool)>,
}

struct Vcpu {
    /// The space whose marks are where gates read them, beside those that [are always](SpaceId::is_always).
    now: SpaceId,
    /// For each space the runs that the vCPU has looked at. What it has forgotten isn't there, so a `TLBI` for spaces that
    /// it has not been in since the last one costs nothing.
    sets: BTreeMap<SpaceId, Known>,
    /// How often it was made to forget something: a walk from before is no word for what it has found since.
    times: u64,
    /// How many runs of programs' own have gone since it [forgot](Runs::leave) what may be of such ones.
    gone: usize,
    /// The runs, in order, whose marks it forgot while gates read them, and when, as long as somebody may not have been
    /// quiet since.
    lost: VecDeque<(Moment, Vec<u32>)>,
    /// Of `sets`, the records that [rest on a wide mapping](Seen::is_wide), and some that have gone since or no longer do.
    wide: BTreeSet<(SpaceId, Its)>,
    /// How often it got a mark.
    marked: u64,
    /// As [`Tally::asks`](crate::Tally::asks).
    asks: [(u64, u64); 4],
    /// Whether a `TLBI` for a range took marks from this vCPU that it [may have again](Runs::give_back), since it looked last.
    is_taken: bool,
    /// From the first to the last addresses of the runs that such ones named and that it may have again. The next program's lie beside
    /// those of the last, and it had no mark for them.
    named: Option<(u64, u64)>,
    /// As [`Tally::given_back`](crate::Tally::given_back).
    given_back: [u64; 5],
    /// Pages that its tables led to, as it used those of a space, and how many `TLBI`s had begun before the last look at each.
    #[cfg(feature = "checks")]
    looked: BTreeMap<(SpaceId, Key), u64>,
}

/// What the tables said by which some pages of a run are found, when a walk led to them all.
#[derive(Clone)]
pub struct Says {
    /// What the registers say of tables of the last level, by a number that is the same for all vCPUs. `None` if there are none.
    pub means: Option<u64>,
    /// The pages are EL0's.
    pub user: bool,
    /// Some page was found for one ASID alone.
    pub is_own: bool,
    /// Each table, in the order of the addresses. A run of EL0 has one, the kernel's some.
    pub tables: Vec<Arc<OfTable>>,
    /// The kernel's larger mappings, which are in no such table: how one page of each was found, in the order of the addresses.
    /// Where that one is found so, all others of it are, as they have the same place in the memory as in the mapping.
    pub blocks: Vec<(Key, Mapping)>,
}

/// What one of them said.
pub struct OfTable {
    /// An address that the table is for.
    pub va: u64,
    /// Which table it is, and what those above it take away.
    pub table: u64,
    /// The place of each page's entry, in order, and what a CPU looks at of it.
    entries: Vec<(u16, u64)>,
    /// For each 4 KiB of the table, the word that was there when it last said the same of these entries: see [`OfTable::is_same`].
    unwritten: [AtomicU64; PARTS_OF_TABLE],
}

/// So many 4 KiB of a table have a word: all of one for pages of 16 KiB. One for 64 KiB, which the guest is told don't exist, is read
/// each time.
const PARTS_OF_TABLE: usize = 4;
/// Entries of 4 KiB.
const IN_PART_OF_TABLE: usize = 512;
/// What stands for the word of 4 KiB where nobody knows one, and where there is no entry to ask for.
const NO_WORD: u64 = 0;
const NO_ENTRY: u64 = u64::MAX;

impl Clone for OfTable {
    /// Whoever wants a copy is about to change it, and the words are of what it says now.
    fn clone(&self) -> OfTable {
        OfTable::new(self.va, self.table, self.entries.clone())
    }
}

impl OfTable {
    /// The entries in the order of their places.
    #[must_use]
    pub fn new(va: u64, table: u64, entries: Vec<(u16, u64)>) -> OfTable {
        OfTable {
            va,
            table,
            entries,
            unwritten: Default::default(),
        }
    }

    /// Whether the table still says the same. `word` says of an entry's place what stands for the 4 KiB around it: as long as that is the
    /// same, no CPU has written there, whichever vCPU asks. `None`: nobody would know of it. A device's writes it doesn't tell of; what a
    /// device fills is a table only once a CPU has made it one. `entry` is what a CPU looks at there now, which nothing but the memory may
    /// change: no register of the vCPU's.
    ///
    /// Reading the entries is most of what a way back costs, so where the word is that of last time they aren't read. A word is noted
    /// if it was read before the first entry behind it, and all of those said the same. This is true whenever it is noted, and by whom,
    /// so nobody else has to know.
    pub fn is_same(
        &self,
        mut word: impl FnMut(u16) -> Option<u64>,
        mut entry: impl FnMut(u16) -> Option<u64>,
    ) -> bool {
        let part_of = |at: u16| usize::from(at) / IN_PART_OF_TABLE;
        let last = self.entries.last();
        if last.is_some_and(|&(at, _)| part_of(at) >= PARTS_OF_TABLE) {
            return self
                .entries
                .iter()
                .all(|&(at, says)| entry(at) == Some(says));
        }
        let (mut now, mut is_known) = ([NO_WORD; PARTS_OF_TABLE], [false; PARTS_OF_TABLE]);
        for (part, noted) in self.unwritten.iter().enumerate() {
            step();
            let noted = noted.load(Ordering::Acquire);
            if noted == NO_ENTRY {
                is_known[part] = true;
                continue;
            }
            now[part] = word((part * IN_PART_OF_TABLE) as u16).unwrap_or(NO_WORD);
            is_known[part] = noted != NO_WORD && noted == now[part];
        }
        if is_known == [true; PARTS_OF_TABLE] {
            return true;
        }
        let mut has = [false; PARTS_OF_TABLE];
        for &(at, says) in &self.entries {
            let part = part_of(at);
            has[part] = true;
            if !is_known[part] && entry(at) != Some(says) {
                return false;
            }
        }
        for part in (0..PARTS_OF_TABLE).filter(|&part| !is_known[part]) {
            let word = if has[part] { now[part] } else { NO_ENTRY };
            step();
            self.unwritten[part].store(word, Ordering::Release);
        }
        true
    }

    /// The entries that it was made of, in the order of their places.
    #[must_use]
    pub fn entries(&self) -> &[(u16, u64)] {
        &self.entries
    }

    /// The same, to change them.
    pub(crate) fn entries_mut(&mut self) -> &mut Vec<(u16, u64)> {
        self.unwritten = Default::default();
        &mut self.entries
    }
}

/// What a table of the last level said of a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Said {
    /// Which table it is, and what those above it take away.
    pub table: u64,
    /// As [`Says::means`].
    pub means: u64,
    /// The place in it.
    pub at: u16,
    /// What a CPU looks at there.
    pub says: u64,
}

/// The bits of an address inside of a mapping.
const fn mask(by: Mapping) -> u64 {
    (1 << by.bits) - 1
}

impl Says {
    /// Of these pages, if one table of the last level said all that are at its addresses, and one larger mapping all that are at its.
    fn of<'a>(pages: impl Iterator<Item = &'a Asked>) -> Option<Says> {
        let mut pages = pages.peekable();
        let user = !pages.peek()?.key.ctx.has(Ctx::EL1);
        let mut tables: BTreeMap<u64, OfTable> = BTreeMap::new();
        let mut says = Says {
            means: None,
            user,
            is_own: false,
            tables: Vec::new(),
            blocks: Vec::new(),
        };
        for page in pages {
            let va = page.key.va_page;
            says.is_own |= page.is_own();
            let Some(Said {
                table,
                means,
                at,
                says: entry,
            }) = page.entry
            else {
                if let Err(at) = says.block_of(page)? {
                    says.blocks.insert(at, (page.key, page.found?));
                }
                continue;
            };
            let its = tables
                .entry(part(va))
                .or_insert_with(|| OfTable::new(va, table, Vec::new()));
            if *says.means.get_or_insert(means) != means || its.table != table {
                return None;
            }
            its.entries_mut().push((at, entry));
        }
        let tables = tables.into_values().map(|mut table| {
            table.entries_mut().sort_unstable();
            Arc::new(table)
        });
        says.tables = tables.collect();
        Some(says)
    }

    /// Whether a larger mapping of a page that no table of the last level has is among these, or else its place there. `None`: it is no
    /// page of the kernel's, or there is another mapping at its addresses.
    fn block_of(&self, page: &Asked) -> Option<Result<(), usize>> {
        let (key, by) = (page.key, page.found.filter(|_| !self.user)?);
        let end = |&(key, by): &(Key, Mapping)| key.va_page >> by.bits << by.bits | mask(by);
        let at = self
            .blocks
            .partition_point(|block| end(block) < key.va_page);
        let Some(&(other, its)) = self.blocks.get(at) else {
            return Some(Err(at));
        };
        if (other.va_page ^ key.va_page) & !mask(its) != 0 {
            return Some(Err(at));
        }
        let place = |key: Key| key.frame.wrapping_sub(key.va_page);
        (its == by && place(other) == place(key)).then_some(Ok(()))
    }

    /// Whether some page was found by a mapping of more than a table's addresses.
    pub(crate) fn is_wide(&self) -> bool {
        self.blocks.iter().any(|(_, by)| is_wide(by.bits))
    }

    /// The table for an address, or where it would be among the others.
    fn table_of(&self, va: u64) -> Result<usize, usize> {
        self.tables
            .binary_search_by_key(&part(va), |table| part(table.va))
    }

    /// Whether this may be [said on](Says::with) of a page, which may be the first one of its table.
    fn goes_with(&self, page: &Asked) -> bool {
        let Some(entry) = page.entry else {
            return self.block_of(page).is_some();
        };
        let table = self.table_of(page.key.va_page);
        let is_its = |at: usize| self.tables[at].table == entry.table;
        self.means.is_none_or(|means| means == entry.means) && table.map_or(true, is_its)
    }

    /// Whether the next one takes its place: of the same tables, as far as the first one tells.
    fn is_before(&self, next: &Says) -> bool {
        let first = |says: &Says| says.tables.first().map(|table| table.table);
        (first(self), self.means) == (first(next), next.means)
    }

    /// The same with what was said since of these pages of `run`, if it is by these tables.
    ///
    /// Until a `TLBI` says that an entry leads elsewhere, the run may have the old page and the new one, at one address. No word of
    /// that entry is for both then, and the pages are to be looked at. And a page may have left while somebody looked at it, and the
    /// other one stays: its entry says nothing of the run.
    fn with<'a>(
        self: Arc<Says>,
        run: &Pages,
        pages: impl Iterator<Item = &'a Asked>,
    ) -> Option<Arc<Says>> {
        let mut says = self;
        for page in pages.filter(|page| run.get(&page.key).is_some()) {
            let va = page.key.va_page;
            if page.is_own() && !says.is_own {
                Arc::make_mut(&mut says).is_own = true;
            }
            let Some(entry) = page.entry else {
                if let Err(at) = says.block_of(page)? {
                    let block = (page.key, page.found?);
                    Arc::make_mut(&mut says).blocks.insert(at, block);
                }
                continue;
            };
            let its = (entry.at, entry.says);
            if says.means.is_none() {
                Arc::make_mut(&mut says).means = Some(entry.means);
            }
            if says.means != Some(entry.means) {
                return None;
            }
            let at = match says.table_of(va) {
                Ok(at) => at,
                Err(at) => {
                    let new = OfTable::new(va, entry.table, vec![its]);
                    Arc::make_mut(&mut says).tables.insert(at, Arc::new(new));
                    continue;
                }
            };
            let table = &says.tables[at];
            if table.table != entry.table {
                return None;
            }
            let place = table.entries.binary_search_by_key(&its.0, |its| its.0);
            if place.is_ok_and(|place| table.entries[place] == its) {
                continue;
            }
            if place.is_ok() && !run.has_one_at(va) {
                return None;
            }
            // Only this table is copied, if somebody else has it.
            let entries = Arc::make_mut(&mut Arc::make_mut(&mut says).tables[at]).entries_mut();
            match place {
                Ok(place) => entries[place] = its,
                Err(place) => entries.insert(place, its),
            }
        }
        Some(says)
    }
}

/// How a vCPU's tables are read, to find whether it may run what others have found.
pub trait Walks {
    /// Whether they lead to these pages now, and by which entry of a table of the last level, if it is one.
    fn look(&mut self, pages: &mut [Asked]);
    /// Whether they say the same now of each, and the vCPU's registers of them.
    fn compare(&mut self, looks: &mut [Look]);
    /// Whether something waits for this vCPU that comes before what it looks for. It is asked, with no lock held, where thousands of pages
    /// leave a run, at some microseconds each: if so nothing is found, and the vCPU is to ask again behind that. And where it gets back
    /// the runs that a `TLBI` took, after some of them: the others wait then.
    fn is_called(&mut self) -> bool {
        false
    }
}

/// A look whether tables still say what they said.
pub struct Look {
    pub says: Arc<Says>,
    /// `None`: it is another table that the vCPU has there.
    pub is_same: Option<bool>,
}

impl Look {
    #[must_use]
    pub fn new(says: &Arc<Says>) -> Look {
        Look {
            says: Arc::clone(says),
            is_same: None,
        }
    }
}

/// Tables that nobody asks for more than their pages.
pub(crate) struct Looks<F>(pub(crate) F);

impl<F: FnMut(&mut [Asked])> Walks for Looks<F> {
    fn look(&mut self, pages: &mut [Asked]) {
        (self.0)(pages);
    }

    fn compare(&mut self, _: &mut [Look]) {}
}

/// The runs that a vCPU knows in one space.
#[derive(Default)]
struct Known {
    /// What a way back and a `TLBI` go through.
    runs: BTreeMap<Its, Seen>,
    /// Those that no way back gives any more, whose mark a `TLBI` took: they wait for somebody who asks. After some minutes they are most.
    rest: BTreeMap<Its, Seen>,
}

impl Known {
    fn get(&self, its: Its) -> Option<&Seen> {
        self.runs.get(&its).or_else(|| self.rest.get(&its))
    }

    fn get_mut(&mut self, its: Its) -> Option<&mut Seen> {
        match self.runs.get_mut(&its) {
            None => self.rest.get_mut(&its),
            seen => seen,
        }
    }

    /// The one that was there before, if there was.
    fn insert(&mut self, its: Its, seen: Seen) -> Option<Seen> {
        let before = self.runs.insert(its, seen);
        before.or_else(|| self.rest.remove(&its))
    }

    fn remove(&mut self, its: Its) {
        self.runs.remove(&its);
        self.rest.remove(&its);
    }

    /// No way back gives it any more.
    fn let_rest(&mut self, its: Its) {
        if let Some(seen) = self.runs.remove(&its) {
            self.rest.insert(its, seen);
        }
    }

    /// It rests no longer.
    fn wake(&mut self, its: Its) -> Option<&mut Seen> {
        match self.runs.entry(its) {
            Entry::Occupied(there) => Some(there.into_mut()),
            Entry::Vacant(place) => Some(place.insert(self.rest.remove(&its)?)),
        }
    }

    fn is_empty(&self) -> bool {
        self.runs.is_empty() && self.rest.is_empty()
    }
}

/// What a set has seen of a run.
struct Seen {
    /// Up to which place of the log, while it has not the mark. `None`: a `TLBI` for a range took everything from the vCPU, which may
    /// [have it again](Runs::give_back).
    to: Option<u64>,
    /// It has the mark.
    has: bool,
    /// What the table said by which the vCPU has found the run, and the end of the run's log then: one of [`Run::says`] at that
    /// time. If a `TLBI` takes the mark, one look tells whether all is as it was, and the run itself is asked for no more than that.
    known: Option<(u64, Arc<Says>)>,
    /// Some page of it was found by a mapping of more than a table.
    is_wide: bool,
    chances: Chances,
}

/// The vCPU that does a `TLBI`, in the space of the tables that it uses at that moment.
pub struct Sender<'a> {
    pub cpu: usize,
    /// Says of some pages whether these tables lead to them now.
    pub look: &'a mut dyn FnMut(&mut [Asked]),
}

/// What came of asking for a run's mark.
pub(crate) enum Asking {
    /// The vCPU has it.
    In,
    /// Its tables don't lead to the page it asked for.
    Astray,
    /// They do, but for one ASID, and what is of this run is found by global mappings.
    Own,
    /// Its tables don't lead to these others of the run.
    Apart(Vec<Key>),
    /// They lead to the page, but to none of the first [`FEW`] others, or of all if there are no more.
    Alone,
    /// They lead to some by a larger mapping than all before, or by the first that is global, which is to be [noted](Inner::ask)
    /// first.
    Wider(Vec<(Key, Mapping)>),
    /// The page is not of this run any more.
    Gone,
}

/// What came of a turn of [`Cache::turn`].
pub(crate) enum Turn {
    /// To ask once more: the vCPU may be let in by now, or somebody else was at the page.
    Again,
    /// First to ask for these runs, one of which the page may come to.
    Look(Vec<u32>),
    /// First to have these pages [leave](Cache::part_on) their run.
    Part(Parting),
    /// The page is none of the vCPU's.
    Never,
}

/// Pages that leave a run together for another, and are not there yet.
pub(crate) struct Parting {
    from: u32,
    /// They fall asleep instead, each by itself.
    sleeps: bool,
    /// `None`: none has left, and the first gets a number for all.
    to: Option<u32>,
    /// That run was there before.
    joins: bool,
    lacked: Lacked,
    pages: Vec<Key>,
    /// Those that have left.
    gone: Vec<Key>,
    /// The vCPU that finds it now, if it is one that comes back to a run whose others are gone from all tables.
    finder: Option<usize>,
}

/// A vCPU that has walked to a page with the cache's lock, which is still held.
struct Finder {
    cpu: usize,
    /// [`Vcpu::times`] before the walk.
    times: u64,
    /// [`Runs::begun`] before it.
    begun: u64,
    found: [Asked; 1],
}

impl Finder {
    fn is_wide(&self) -> bool {
        self.found[0].found.is_some_and(|by| is_wide(by.bits))
    }
}

impl Parting {
    /// They come to this run, which the vCPU has the mark of, as it finds them.
    pub(crate) fn found_by(self, cpu: usize, to: u32) -> Parting {
        Parting {
            to: Some(to),
            finder: Some(cpu),
            ..self
        }
    }

    /// Whether they sleep, and no gate is asked for them any more.
    pub(crate) fn sleeps(&self) -> bool {
        self.sleeps
    }

    /// The one that leaves next, without those that have gone meanwhile or come to another run. The same one as long as the cache's lock is held.
    pub(crate) fn next(&mut self, runs: &Runs) -> Option<Key> {
        let run = runs.run(self.from)?;
        while let Some(&key) = self.pages.last() {
            // One that sleeps may have been found and woken since. It stays then.
            let is_there = if self.sleeps {
                run.pages.is_named(&key)
            } else {
                run.pages.get(&key).is_some()
            };
            if is_there {
                return Some(key);
            }
            self.pages.pop();
        }
        None
    }
}

/// What is to leave a run of which a vCPU has not found these pages.
///
/// First those that a `TLBI` was for since they came: the kernel has taken their entries away, to see which are in use or to have the
/// memory, and mostly for all programs. They sleep, so that each comes back to the run that it is looked for from. With a run of
/// their own they would stay there as long as anybody runs them: after ten minutes of macOS a vCPU had twice as many runs to look at.
/// With none left, the others [part](split): they are pages that one program has and another one hasn't, and would come and go for ever.
pub(crate) fn apart(runs: &Runs, from: u32, pages: Vec<Key>) -> Option<Parting> {
    let named: Vec<Key> = {
        let run = runs.run(from)?;
        let pages = pages.iter().copied();
        pages.filter(|key| run.pages.is_named(key)).collect()
    };
    if named.is_empty() {
        return split(runs, from, pages);
    }
    Some(Parting {
        from,
        sleeps: true,
        to: None,
        joins: false,
        lacked: Lacked::NONE,
        pages: named,
        gone: Vec::new(),
        finder: None,
    })
}

/// Those of these pages that are to leave a run together, as somebody has not found them beside the others: they, or the
/// others, if these are fewer.
pub(crate) fn split(runs: &Runs, from: u32, mut pages: Vec<Key>) -> Option<Parting> {
    let run = runs.run(from)?;
    let lacked = run.lacked;
    // Somebody else may have parted it since these were found not to be the vCPU's.
    pages.retain(|key| run.pages.get(key).is_some());
    if 2 * pages.len() > run.pages.all.len() {
        pages.sort_unstable();
        let others = run.pages.iter().map(|(key, _)| key);
        pages = others
            .filter(|key| pages.binary_search(key).is_err())
            .collect();
    }
    let (to, gone) = (None, Vec::new());
    (!pages.is_empty()).then_some(Parting {
        from,
        sleeps: false,
        to,
        joins: false,
        lacked,
        pages,
        gone,
        finder: None,
    })
}

/// The table of the last level that a page was found by. None for the kernel's, whose run is of many tables.
fn table_of(found: &Asked) -> Option<u64> {
    let said = found.entry.as_ref()?;
    (!found.key.ctx.has(Ctx::EL1)).then_some(said.table)
}

/// The run that a page comes to.
enum Comes {
    /// The vCPU has its mark.
    To(u32),
    /// It has not, but nobody has seen that its table lacks any page of it.
    Near(u32),
    /// To one of these, if the vCPU finds all of its pages.
    Look(Vec<u32>),
    /// To a new one.
    New,
}

impl Pages {
    const fn new(ctx: Ctx) -> Pages {
        Pages {
            ctx,
            all: BTreeMap::new(),
        }
    }

    fn iter(&self) -> impl Iterator<Item = (Key, Mapping)> {
        self.all.iter().map(|(&at, &(by, _))| (self.key(at), by))
    }

    fn key(&self, (va_page, frame): (u64, u64)) -> Key {
        Key {
            frame,
            va_page,
            ctx: self.ctx,
        }
    }

    fn get(&self, key: &Key) -> Option<&Mapping> {
        self.all.get(&(key.va_page, key.frame)).map(|(by, _)| by)
    }

    /// Whether no more than one is at this address.
    fn has_one_at(&self, va_page: u64) -> bool {
        self.all.range((va_page, 0)..=(va_page, u64::MAX)).count() <= 1
    }

    fn get_mut(&mut self, key: &Key) -> Option<&mut Mapping> {
        let its = self.all.get_mut(&(key.va_page, key.frame));
        its.map(|(by, _)| by)
    }

    /// Those that a `TLBI` for some addresses is for, or so many of them that [`Run::note_all`] needs no more, and whether some
    /// space has one by a global mapping. None has an address outside `wide`. All are [noted](Pages::is_named).
    fn name(&mut self, va: &RangeInclusive<u64>, wide: &RangeInclusive<u64>) -> (Vec<Key>, bool) {
        let first = wide.start() & !(PAGE - 1);
        let (mut some, mut is_global, ctx) = (Vec::new(), false, self.ctx);
        let its = self.all.range_mut((first, 0)..=(*wide.end(), u64::MAX));
        for (&(va_page, frame), (by, is_named)) in its {
            let bits = by.bits.max(PAGE.ilog2()) as u8;
            let its = around(&(va_page..=va_page), bits);
            if its.start() <= va.end() && va.start() <= its.end() {
                (is_global, *is_named) = (is_global | by.global, true);
                if some.len() <= LOG / 2 {
                    some.push(Key {
                        frame,
                        va_page,
                        ctx,
                    });
                }
            }
        }
        (some, is_global)
    }

    fn put(&mut self, key: &Key, by: Mapping) {
        self.all.insert((key.va_page, key.frame), (by, false));
    }

    fn take(&mut self, key: &Key) -> Option<Mapping> {
        let its = self.all.remove(&(key.va_page, key.frame));
        its.map(|(by, _)| by)
    }

    /// Whether a `TLBI` was for a page of the run since it came.
    fn is_named(&self, key: &Key) -> bool {
        let its = self.all.get(&(key.va_page, key.frame));
        its.is_some_and(|&(_, is_named)| is_named)
    }
}

impl Run {
    const fn new() -> Run {
        Run {
            whose: (Ctx(0), 0, false),
            pages: Pages::new(Ctx(0)),
            log: VecDeque::new(),
            first: 0,
            read: 0,
            held: BTreeSet::new(),
            many: MANY,
            left: Moment::PAST,
            says: Vec::new(),
            leaves: None,
            followed: 0,
            lacked: Lacked::NONE,
        }
    }

    fn end(&self) -> u64 {
        self.first + self.log.len() as u64
    }

    /// What tables said of all its pages, the last one first.
    fn says_now(&self) -> impl Iterator<Item = &Arc<Says>> {
        let now = self.says.iter().rev();
        now.filter(|(end, _)| *end == self.end())
            .map(|(_, says)| says)
    }

    /// A table says that now. By it a vCPU has the mark without the log: a page that left and comes again [is noted](Run::note) behind it,
    /// even if nobody has read of it since it came before. The table may lead elsewhere from its address by now.
    fn note_says(&mut self, says: Arc<Says>) {
        self.read = self.end();
        self.says.retain(|(_, before)| !before.is_before(&says));
        if self.says.len() == TABLES {
            self.says.remove(0);
        }
        self.says.push((self.end(), says));
    }

    /// What the table said up to this place of the log by which these pages are found, with what it says of them now.
    fn says_with<'a>(
        &mut self,
        to: u64,
        pages: impl Iterator<Item = &'a Asked> + Clone,
    ) -> Option<Arc<Says>> {
        let first = pages.clone().next()?;
        let is_its = |(end, says): &(u64, Arc<Says>)| *end == to && says.goes_with(first);
        let at = self.says.iter().position(is_its)?;
        self.says.remove(at).1.with(&self.pages, pages)
    }

    /// Whether a set has seen so much of it that the log has the rest.
    fn has_rest(&self, seen: &Seen) -> bool {
        seen.to.is_some_and(|to| to >= self.first)
    }

    /// Whether a vCPU that has found the page so may have the mark for it, with nothing to [note](Asking::Wider) before.
    fn has_as(&self, page: &Asked) -> bool {
        let (_, _, is_common) = self.whose;
        page.found.is_some_and(|by| {
            let its = self.pages.get(&page.key);
            let is_known = its.is_some_and(|its| by.bits <= its.bits && by.global <= its.global);
            is_known && (by.global || !is_common)
        })
    }

    /// Everybody without the mark is to look at a page.
    fn note(&mut self, key: &Key, is_tlbi: bool) {
        // The log is short, and nobody reads a page twice that is there twice. Who has read it, though, has to read again.
        let mut unread = self
            .log
            .range(self.read.saturating_sub(self.first) as usize..);
        if unread.any(|&(other, by_tlbi)| other == *key && by_tlbi >= is_tlbi) {
            return;
        }
        if self.log.len() == LOG {
            self.log.pop_front();
            self.first += 1;
        }
        self.log.push_back((*key, is_tlbi));
    }

    /// The same for some pages that a `TLBI` is for. If there are many, everybody is to look at all: that is less than to read
    /// them all from the log.
    fn note_all<'a>(&mut self, pages: impl ExactSizeIterator<Item = &'a Key> + Clone) {
        for key in pages.clone() {
            if let Some((_, is_named)) = self.pages.all.get_mut(&(key.va_page, key.frame)) {
                *is_named = true;
            }
        }
        if pages.len() <= LOG / 2 {
            return pages.for_each(|key| self.note(key, true));
        }
        // Behind all that anybody has read.
        self.first = self.end() + 1;
        self.log.clear();
    }

    /// The pages that a set has to look at before it gets the mark, each once, in lists of which the first has one page: `key`, if
    /// there is one. And why, as in [`Vcpu::asks`].
    fn unread(
        &self,
        seen: Option<&Seen>,
        has_forgotten: bool,
        key: Option<&Key>,
    ) -> (Vec<Vec<Asked>>, usize) {
        let from = seen.and_then(|seen| seen.to?.checked_sub(self.first));
        let Some(from) = from else {
            let all = key.into_iter().copied().chain(self.others(key, None));
            // Of a large run those come first that say whether it is worth to look at the rest.
            let all = all.take(if self.is_large() {
                1 + few()
            } else {
                usize::MAX
            });
            return (in_pieces(all, true), usize::from(has_forgotten));
        };
        let log = self.log.range(from as usize..);
        let is_tlbi = log.clone().any(|&(_, is_tlbi)| is_tlbi);
        let mut others: Vec<Key> = log.map(|&(key, _)| key).collect();
        others.sort_unstable();
        others.dedup();
        others.retain(|other| key != Some(other) && self.pages.get(other).is_some());
        let pages = in_pieces(key.into_iter().copied().chain(others), true);
        (pages, if is_tlbi { 2 } else { 3 })
    }

    /// Whether the first pages that a set looks at are not all.
    fn is_large(&self) -> bool {
        self.pages.all.len() > 1 + few()
    }

    /// All its pages but `key`, in order, or those behind another one.
    fn others(&self, key: Option<&Key>, behind: Option<Key>) -> impl Iterator<Item = Key> {
        let from = behind.map_or(Bound::Unbounded, |key| {
            Bound::Excluded((key.va_page, key.frame))
        });
        let all = self.pages.all.range((from, Bound::Unbounded));
        let all = all.map(|(&at, _)| self.pages.key(at));
        all.filter(move |other| key != Some(other))
    }
}

/// So many as go in a piece; if it `begins`, the first alone and then [`FEW`] before that.
fn in_pieces(mut pages: impl Iterator<Item = Key>, begins: bool) -> Vec<Vec<Asked>> {
    let (mut lists, mut most) = (Vec::new(), if begins { 1 } else { PIECE });
    loop {
        let list = pages.by_ref().take(most);
        let list: Vec<Asked> = list.map(Asked::new).collect();
        if list.is_empty() {
            return lists;
        }
        most = if begins && lists.is_empty() {
            few()
        } else {
            PIECE
        };
        lists.push(list);
    }
}

impl Vcpu {
    fn new() -> Vcpu {
        Vcpu {
            now: SpaceId::GLOBAL,
            sets: BTreeMap::new(),
            times: 0,
            gone: 0,
            lost: VecDeque::new(),
            wide: BTreeSet::new(),
            marked: 0,
            asks: [(0, 0); 4],
            is_taken: false,
            named: None,
            given_back: [0; 5],
            #[cfg(feature = "checks")]
            looked: BTreeMap::new(),
        }
    }

    /// Its tables lead to these pages, by looks behind the time when so many `TLBI`s had [begun](Runs::begun).
    fn has_looked(&mut self, space: SpaceId, pages: impl Iterator<Item = Key>, begun: u64) {
        #[cfg(feature = "checks")]
        for key in pages {
            /// What is forgotten for room is not known, and no word against a mark.
            const MOST: usize = 1 << 13;
            if self.looked.len() == MOST {
                self.looked.clear();
            }
            let last = self.looked.entry((space, key)).or_insert(begun);
            *last = begun.max(*last);
        }
        #[cfg(not(feature = "checks"))]
        let _ = (space, pages, begun);
    }

    /// The space that the vCPU goes by for a run.
    fn space(&self, (ctx, _, is_common): Whose) -> SpaceId {
        if ctx.has(Ctx::EL1) {
            SpaceId::GLOBAL
        } else if is_common {
            SpaceId::COMMON
        } else {
            self.now
        }
    }

    /// Whether gates read the marks of this space.
    fn is_in_use(&self, space: SpaceId) -> bool {
        space.is_always() || self.now == space
    }

    fn seen(&self, space: SpaceId, its: Its) -> Option<&Seen> {
        self.sets.get(&space)?.get(its)
    }

    fn seen_mut(&mut self, space: SpaceId, its: Its) -> Option<&mut Seen> {
        self.sets.get_mut(&space)?.get_mut(its)
    }

    /// It keeps no table's word of the run, which is about to be extended: that takes a copy as long as somebody else has it.
    fn let_go(&mut self, space: SpaceId, its: Its) {
        if let Some(seen) = self.seen_mut(space, its) {
            seen.known = None;
        }
    }

    /// It has found a page of the run by a mapping of [more than a table](Seen::is_wide). Whoever leaves it the mark says so with the same
    /// hold of its lock, or a `TLBI` for another part of that mapping looks for no run of it.
    fn goes_wide(&mut self, space: SpaceId, its: Its) {
        if let Some(seen) = self.seen_mut(space, its) {
            seen.is_wide = true;
            self.wide.insert((space, its));
        }
    }

    fn has(&self, space: SpaceId, its: Its) -> bool {
        self.seen(space, its).is_some_and(|seen| seen.has)
    }

    /// When it last forgot the mark of a run that it may have been in.
    fn lost(&self, number: u32) -> Moment {
        let its = |(_, numbers): &&(Moment, Vec<u32>)| numbers.binary_search(&number).is_ok();
        let last = self.lost.iter().rfind(its);
        last.map_or(Moment::PAST, |&(moment, _)| moment)
    }
}

/// The locks of vCPUs, one at a time, for a walk over [sets](Set) in their order. Those of a vCPU are next to each other, one for each
/// space, and there may be a hundred of ten programs. The lock is taken once for them.
struct EachVcpu<'a> {
    runs: &'a Runs,
    now: Option<(usize, Guard<'a, Vcpu>)>,
    /// When the vCPUs so far [forgot](Vcpu::lost) the mark of this run last. It is read with the same hold of a vCPU's lock as whether it
    /// has the mark: in between it could lose it.
    left: (u32, Moment),
}

impl EachVcpu<'_> {
    fn at(&mut self, cpu: usize) -> &mut Vcpu {
        // Before the next one: nobody has two of these.
        self.now.take_if(|(its, _)| *its != cpu);
        let (runs, (number, left)) = (self.runs, &mut self.left);
        let (_, vcpu) = self.now.get_or_insert_with(|| {
            let vcpu = runs.vcpu(cpu);
            *left = (*left).max(vcpu.lost(*number));
            (cpu, vcpu)
        });
        vcpu
    }
}

impl Runs {
    fn new(marks: Marks, waits: Waits) -> Runs {
        Runs {
            all: Chunked::new(room(MARKS), move || Lock::new(Run::new(), waits)),
            vcpus: (0..marks.cpus())
                .map(|_| Lock::new(Vcpu::new(), waits))
                .collect(),
            wider: Wider::new(marks.cpus()),
            marks,
            unmarked: AtomicU64::new(0),
            looked: [const { AtomicU64::new(0) }; 2],
            named: [const { AtomicU64::new(0) }; 2],
            aged: [const { AtomicU64::new(0) }; 2],
            noted: AtomicU64::new(0),
            #[cfg(feature = "checks")]
            tlbis: AtomicU64::new(0),
        }
    }

    /// How many `TLBI`s have begun, for the feature `checks` alone. Without them it is always 0.
    fn begun(&self) -> u64 {
        #[cfg(feature = "checks")]
        return self.tlbis.load(Ordering::SeqCst);
        #[cfg(not(feature = "checks"))]
        0
    }

    /// A `TLBI` begins. Its number.
    #[cfg(feature = "checks")]
    pub(crate) fn tlbi(&self) -> u64 {
        self.tlbis.fetch_add(1, Ordering::SeqCst)
    }

    /// By which mapping a page of a run was found, and how many `TLBI`s had begun before vCPU `cpu` looked at it last.
    #[cfg(feature = "checks")]
    pub(crate) fn walked(
        &self,
        cpu: usize,
        number: u32,
        key: &Key,
    ) -> Option<(Mapping, Option<u64>)> {
        let run = self.run(number)?;
        let by = *run.pages.get(key)?;
        let vcpu = self.vcpu(cpu);
        let its = (vcpu.space(run.whose), *key);
        Some((by, vcpu.looked.get(&its).copied()))
    }

    /// Takes one of the locks. Each is held for a few reads and writes, but for the last of [`TRIES`].
    #[cfg_attr(any(test, feature = "counts"), track_caller)]
    fn have<'a, T>(&self, lock: &'a Lock<T>) -> Guard<'a, T> {
        #[cfg(test)]
        crate::tests::LOCKED.with(|locked| locked.set(locked.get() + 1));
        lock.lock()
    }

    /// For the sets of this run.
    fn each_vcpu(&self, number: u32) -> EachVcpu<'_> {
        EachVcpu {
            runs: self,
            now: None,
            left: (number, Moment::PAST),
        }
    }

    /// `None`: there never was one with that number.
    #[cfg_attr(any(test, feature = "counts"), track_caller)]
    fn run(&self, number: u32) -> Option<Guard<'_, Run>> {
        let run = self.all.get(number)?;
        Some(self.have(run))
    }

    #[cfg_attr(any(test, feature = "counts"), track_caller)]
    fn vcpu(&self, cpu: usize) -> Guard<'_, Vcpu> {
        #[cfg(test)]
        tests::meanwhile();
        self.have(&self.vcpus[cpu])
    }

    pub(crate) fn has(&self, cpu: usize, number: u32) -> bool {
        self.marks.has(cpu, number)
    }

    /// As [`Cache::look_over_marks`].
    #[cfg(feature = "checks")]
    pub(crate) fn wrong_mark(&self) -> Option<(usize, u32)> {
        for number in 0..MARKS as u32 {
            // The lowest numbers go first.
            let run = self.run(number)?;
            for cpu in 0..self.vcpus.len() {
                let vcpu = self.vcpu(cpu);
                let its = vcpu.sets.iter();
                let which = (run.whose.1, number);
                let mut found =
                    its.filter(|(_, known)| known.get(which).is_some_and(|seen| seen.has));
                let is_known = |space: SpaceId| {
                    let of = vcpu.space(run.whose);
                    let is_of = of == space || !of.is_always() && !space.is_always();
                    is_of && !run.pages.all.is_empty() && run.held.contains(&(cpu, space))
                };
                let is_in_use = found.clone().any(|(&space, _)| vcpu.is_in_use(space));
                if self.marks.has(cpu, number) != is_in_use
                    || !found.all(|(&space, _)| is_known(space))
                {
                    return Some((cpu, number));
                }
            }
        }
        None
    }

    /// Whether the run is of a common space, and some of its pages behind the first `seen`. `None`: it is of the other level.
    #[cfg(feature = "checks")]
    pub(crate) fn pages_of(
        &self,
        number: u32,
        el1: bool,
        seen: usize,
        most: usize,
    ) -> Option<(bool, Vec<Key>)> {
        let run = self.run(number)?;
        let (ctx, _, is_common) = run.whose;
        let pages = run.pages.iter().skip(seen).take(most);
        (ctx.has(Ctx::EL1) == el1).then(|| (is_common, pages.map(|(key, _)| key).collect()))
    }

    #[cfg(feature = "checks")]
    pub(crate) fn has_page(&self, number: u32, key: &Key) -> bool {
        self.run(number)
            .is_some_and(|run| run.pages.get(key).is_some())
    }

    /// Does something with the locks of a run and of a vCPU held.
    #[cfg(feature = "checks")]
    pub(crate) fn holding<T>(&self, cpu: usize, number: u32, act: impl FnOnce() -> T) -> T {
        let _run = self.run(number);
        let _vcpu = self.vcpu(cpu);
        act()
    }

    /// Another space's marks go to where gates read them. The vCPU is in no code of the one before, nor will it come back
    /// there but by a gate.
    fn go_to(&self, cpu: usize, space: SpaceId) {
        let vcpu = &mut *self.vcpu(cpu);
        let before = core::mem::replace(&mut vcpu.now, space);
        if before == space {
            return;
        }
        for (space, is_there) in [(before, false), (space, true)] {
            if space.is_always() {
                continue;
            }
            let runs = vcpu.sets.get(&space).into_iter();
            let runs = runs.flat_map(|known| &known.runs);
            for (&(_, number), _) in runs.filter(|(_, seen)| seen.has) {
                if is_there {
                    self.marks.set(cpu, number);
                } else {
                    self.marks.take(cpu, number);
                }
            }
        }
    }

    /// Takes the mark of a run from those sets that `which` names. Whether a vCPU may be in the run by it now. `left` has
    /// those that had forgotten it.
    fn take(
        &self,
        number: u32,
        run: &mut Run,
        moments: &Moments,
        mut which: impl FnMut(Set, &mut Vcpu) -> bool,
    ) -> bool {
        let (end, its, mut any) = (run.end(), (run.whose.1, number), false);
        let Run {
            held, left, read, ..
        } = run;
        let mut vcpus = self.each_vcpu(number);
        held.retain(|&(cpu, space)| {
            let vcpu = vcpus.at(cpu);
            if !which((cpu, space), vcpu) {
                return true;
            }
            let is_in_use = vcpu.is_in_use(space);
            if let Some(seen) = vcpu.seen_mut(space, its).filter(|seen| seen.has) {
                (seen.has, seen.to) = (false, Some(end));
                *read = end;
                if is_in_use {
                    any = true;
                    self.marks.take(cpu, number);
                    moments.lose(cpu, moments.next());
                }
            }
            false
        });
        // Of those that keep the mark as well: it is a little later than it has to be.
        *left = (*left).max(vcpus.left.1);
        any
    }

    /// A set has looked at every page, and they stand. What the tables said of them then, if that is known, and whether some page was found
    /// by a mapping of [more than a table](Seen::is_wide).
    fn mark(
        &self,
        number: u32,
        run: &mut Run,
        (cpu, vcpu): (usize, &mut Vcpu),
        space: SpaceId,
        (known, is_wide): (Option<Arc<Says>>, bool),
    ) {
        let end = run.end();
        run.read = end;
        let known = known.or_else(|| run.says_now().next().cloned());
        let its = (run.whose.1, number);
        let before = vcpu.seen(space, its).map(|seen| seen.chances);
        let seen = Seen {
            to: Some(run.end()),
            has: true,
            known: known.map(|says| (end, says)),
            is_wide,
            chances: before.map_or_else(Chances::new, Chances::asked),
        };
        if is_wide {
            vcpu.wide.insert((space, its));
        }
        let before = vcpu.sets.entry(space).or_default().insert(its, seen);
        if !before.is_some_and(|before| before.has) {
            self.has_now(number, run, (cpu, vcpu), space);
        }
    }

    /// A vCPU that has found the page that came to a run last has seen all of it, if it had the mark before, and was not made to
    /// forget anything since its walk.
    fn keeps(&self, finder: &Finder, number: u32, run: &mut Run) {
        let vcpu = &mut *self.vcpu(finder.cpu);
        let space = vcpu.space(run.whose);
        let seen = vcpu.seen(space, (run.whose.1, number));
        let Some(is_wide) = seen.filter(|seen| seen.has).map(|seen| seen.is_wide) else {
            return;
        };
        if vcpu.times == finder.times {
            let keys = finder.found.iter().map(|page| page.key);
            vcpu.has_looked(space, keys, finder.begun);
            self.mark(number, run, (finder.cpu, vcpu), space, (None, is_wide));
        }
    }

    /// Says of the vCPUs that have found code by a mapping of more than a table whether some of that is left. As long as it is, every
    /// `TLBI` comes here, whatever it names.
    fn look_for_wider(&self, moments: &Moments) {
        for cpu in (0..self.vcpus.len()).filter(|&cpu| self.wider.has(cpu)) {
            let vcpu = &mut *self.vcpu(cpu);
            let Vcpu { wide, sets, .. } = vcpu;
            wide.retain(|(space, its)| {
                let seen = sets.get(space).and_then(|known| known.get(*its));
                seen.is_some_and(|seen| seen.is_wide)
            });
            if wide.is_empty() {
                // It may be on its way with another one, that it noted before its last walk and is not among these yet.
                vcpu.times += 1;
                self.wider.leave(cpu, moments);
            }
        }
    }

    /// The vCPUs that have the mark of a run in some space, and there not that of another run with the same addresses. And when a vCPU
    /// [forgot](Vcpu::lost) the first one last.
    fn having(&self, number: u32, run: &Run, but: u32) -> (BTreeSet<usize>, Moment) {
        let [its, other] = [number, but].map(|number| (run.whose.1, number));
        let mut vcpus = self.each_vcpu(number);
        let held = run.held.iter().filter(|&&(cpu, space)| {
            let vcpu = vcpus.at(cpu);
            vcpu.has(space, its) && !vcpu.has(space, other)
        });
        let late = held.map(|&(cpu, _)| cpu).collect();
        (late, vcpus.left.1)
    }

    /// It had not before.
    fn has_now(&self, number: u32, run: &mut Run, (cpu, vcpu): (usize, &mut Vcpu), space: SpaceId) {
        run.held.insert((cpu, space));
        if vcpu.is_in_use(space) {
            self.marks.set(cpu, number);
        }
        vcpu.marked += 1;
    }

    /// A `TLBI` is for these pages of a run, some of them global or not, of these spaces or of all. A vCPU may be in it by a mark that
    /// this took, or that it lost before: [`Run::left`] is for both.
    ///
    /// `stays` is a vCPU whose tables have led to all of the pages since the `TLBI`, and what [had begun](Runs::begun) before it looked. It would be given the mark at once if it asked, so it
    /// keeps the one that it has.
    fn unmark(
        &self,
        number: u32,
        run: &mut Run,
        (pages, is_global): (&[Key], bool),
        spaces: Option<&RangeInclusive<SpaceId>>,
        stays: Option<(usize, u64)>,
        moments: &Moments,
    ) {
        let stays = stays.map(|(cpu, begun)| {
            let vcpu = &mut *self.vcpu(cpu);
            let space = vcpu.space(run.whose);
            vcpu.has_looked(space, pages.iter().copied(), begun);
            (cpu, space)
        });
        let any = self.take(number, run, moments, |set, _| {
            let is_named = spaces.is_none_or(|spaces| spaces.contains(&set.1));
            (is_named || is_global || set.1.is_always()) && Some(set) != stays
        });
        run.note_all(pages.iter());
        if any {
            run.left = moments.next();
            self.unmarked.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// What a vCPU that has a run's mark finds of some of its pages. `None`: it hasn't, or they are many.
    fn found_by(&self, sender: &mut Sender<'_>, number: u32, keys: &[Key]) -> Option<Vec<Asked>> {
        if keys.len() > LOG / 2 || !self.marks.has(sender.cpu, number) {
            return None;
        }
        let mut pages: Vec<Asked> = keys.iter().copied().map(Asked::new).collect();
        (sender.look)(&mut pages);
        Some(pages)
    }

    /// Somebody else has the run's lock during `act`.
    #[cfg(test)]
    pub(crate) fn hold<T>(&self, number: u32, act: impl FnOnce() -> T) -> T {
        let _held = self.run(number);
        act()
    }

    /// Whether no vCPU has the mark, nor is there still.
    pub(crate) fn is_unused(&self, number: u32, moments: &Moments) -> bool {
        let left = self.is_left_since(number);
        left.is_some_and(|left| moments.passed(left))
    }

    /// Since when no vCPU has the mark: one that was not quiet since then may be there still. `None`: one has it.
    pub(crate) fn is_left_since(&self, number: u32) -> Option<Moment> {
        let Some(mut run) = self.run(number) else {
            return Some(Moment::PAST);
        };
        self.has_left(number, &mut run).then_some(run.left)
    }

    /// Whether no vCPU has the mark.
    fn is_forgotten(&self, number: u32) -> bool {
        let Some(mut run) = self.run(number) else {
            return true;
        };
        self.has_left(number, &mut run)
    }

    /// The same for one whose lock is held. Mostly the first set has it, and there may be a hundred.
    fn has_left(&self, number: u32, run: &mut Run) -> bool {
        let its = (run.whose.1, number);
        let mut vcpus = self.each_vcpu(number);
        let mut held = run.held.iter();
        if held.any(|&(cpu, space)| vcpus.at(cpu).has(space, its)) {
            return false;
        }
        drop(vcpus);
        self.sweep(number, run);
        true
    }

    /// Has vCPUs forget what they have seen of a run that is gone. Programs that are away may have seen it as well, and are too many
    /// to look at each time: so after every [`PIECE`] of such runs all is forgotten that nobody has a mark for, and there are never
    /// more of these records than that beside those of runs that are there.
    fn leave(&self, number: u32, whose: Whose) {
        for vcpu in &self.vcpus {
            let vcpu = &mut *self.have(vcpu);
            let space = vcpu.space(whose);
            if let Some(known) = vcpu.sets.get_mut(&space) {
                known.remove((whose.1, number));
            }
            if space.is_always() {
                continue;
            }
            vcpu.gone += 1;
            if vcpu.gone == PIECE {
                vcpu.gone = 0;
                for known in vcpu.sets.values_mut() {
                    known.runs.retain(|_, seen| seen.has);
                    known.rest.clear();
                }
            }
        }
    }

    /// How many runs a vCPU has a record of, in all spaces.
    #[cfg(test)]
    pub(crate) fn records(&self, cpu: usize) -> usize {
        let vcpu = self.vcpu(cpu);
        let its = |known: &Known| known.runs.len() + known.rest.len();
        vcpu.sets.values().map(its).sum()
    }

    /// Leaves out the sets that have forgotten the mark.
    fn sweep(&self, number: u32, run: &mut Run) {
        let its = (run.whose.1, number);
        let Run { held, left, .. } = run;
        let mut vcpus = self.each_vcpu(number);
        held.retain(|&(cpu, space)| vcpus.at(cpu).has(space, its));
        *left = (*left).max(vcpus.left.1);
        // So each that comes pays for two that are looked at, however many have come and gone.
        run.many = MANY.max(2 * run.held.len());
    }

    /// Has vCPU `cpu` look at what it has not seen of a run, and gives it the mark if its tables lead to all of that, and to
    /// `key`. Without one, any page that they don't lead to is enough to know that the run is not for it.
    ///
    /// The number is one that a page had since the vCPU was quiet last, so it is no other run's by now.
    pub(crate) fn ask(
        &self,
        cpu: usize,
        number: u32,
        key: Option<&Key>,
        walks: &mut dyn Walks,
    ) -> Asking {
        // The page asked for is of the run, or it asks for another next.
        if self.has_again(cpu, number, walks) {
            let run = self.run(number);
            let is_its = |run: Guard<'_, Run>| key.is_none_or(|key| run.pages.get(key).is_some());
            return if run.is_some_and(is_its) {
                Asking::In
            } else {
                Asking::Gone
            };
        }
        self.walk(cpu, number, key, walks)
    }

    /// The same, by a look at each page that is new to the vCPU.
    fn walk(&self, cpu: usize, number: u32, key: Option<&Key>, walks: &mut dyn Walks) -> Asking {
        for tries in 1.. {
            let Some(mut run) = self.run(number) else {
                return Asking::Gone;
            };
            if key.is_some_and(|key| run.pages.get(key).is_none()) || run.pages.all.is_empty() {
                return Asking::Gone;
            }
            if run.held.len() >= run.many {
                self.sweep(number, &mut run);
            }
            let mut vcpu = self.vcpu(cpu);
            let space = vcpu.space(run.whose);
            let is_common = run.whose.2;
            let its = (run.whose.1, number);
            let seen = vcpu.seen(space, its);
            if seen.is_some_and(|seen| seen.has) {
                return Asking::In;
            }
            // Unless that was left out of it since, which only counts it as a new one.
            let has_forgotten =
                seen.is_some_and(|seen| seen.to.is_none()) || run.held.contains(&(cpu, space));
            let (mut pages, why) = run.unread(seen, has_forgotten, key);
            // Then these are not all.
            let is_large = why < 2 && run.is_large();
            // Up to where it is known what a table said of the pages that it need not look at now.
            let known = seen.and_then(|seen| seen.to);
            vcpu.asks[why].0 += 1;
            let (end, times, noted) = (run.end(), vcpu.times, self.noted.load(Ordering::SeqCst));
            let begun = self.begun();
            run.read = end;
            // The last time nobody gets in between.
            let kept = (tries > TRIES).then_some((run, vcpu));
            let may_be_noted = kept.is_none();
            let is_own = |by: Mapping| is_common && !by.global;
            let stands = |page: &Asked| page.found.is_some_and(|by| !is_own(by));
            let mut walked = 0;
            let (mut stops, mut is_alone) = (false, false);
            for (at, pages) in pages.iter_mut().enumerate() {
                walks.look(pages);
                walked += pages.len();
                // The one that is asked for, or any: one will do to say no.
                stops = at == 0 && !pages.iter().all(stands);
                is_alone = at == 1 && key.is_some() && why < 2 && !pages.iter().any(stands);
                if stops || is_alone {
                    break;
                }
            }
            if is_large && !stops && !is_alone {
                let last = pages.iter().flatten().next_back().map(|page| page.key);
                let all = |run: &Run| in_pieces(run.others(key, last), false);
                let mut rest = match &kept {
                    Some((run, _)) => all(run),
                    None => match self.run(number) {
                        // Whatever came meanwhile may stand before the last.
                        Some(run) if run.end() == end => all(&run),
                        _ => continue,
                    },
                };
                for pages in &mut rest {
                    walks.look(pages);
                    walked += pages.len();
                }
                pages.append(&mut rest);
            }
            let (mut run, mut vcpu) = match kept {
                Some(kept) => kept,
                None => match self.run(number) {
                    Some(run) => (run, self.vcpu(cpu)),
                    None => return Asking::Gone,
                },
            };
            vcpu.asks[why].1 += walked as u64;
            let first = pages.iter().flatten().next().filter(|_| key.is_some());
            if first.is_some_and(|page| page.found.is_some_and(is_own)) {
                return Asking::Own;
            }
            let (mut wrong, mut wider) = (Vec::new(), Vec::new());
            for &Asked { key, found, .. } in pages.iter().flatten().take(walked) {
                // The others are for the next time.
                if wrong.len().max(wider.len()) == PIECE {
                    break;
                }
                let Some(by) = found.filter(|&by| !is_own(by)) else {
                    wrong.push(key);
                    continue;
                };
                // Before anybody gets the mark for it: a `TLBI` that names another address or ASID may be for it too.
                if by != Mapping::PAGE
                    && let Some(its) = run.pages.get(&key)
                    && (by.bits > its.bits || by.global && !its.global)
                {
                    wider.push((key, by));
                }
            }
            if let (Some(key), Some(first)) = (key, wrong.first())
                && key == first
            {
                return Asking::Astray;
            }
            if is_alone {
                return Asking::Alone;
            }
            if !wrong.is_empty() {
                return Asking::Apart(wrong);
            }
            if !wider.is_empty() {
                return Asking::Wider(wider);
            }
            if key.is_some_and(|key| run.pages.get(key).is_none()) || run.pages.all.is_empty() {
                return Asking::Gone;
            }
            step();
            let is_noted = may_be_noted && self.noted.load(Ordering::SeqCst) != noted;
            if vcpu.times != times || is_noted {
                continue;
            }
            let looked = pages.iter().flatten().take(walked);
            vcpu.has_looked(space, looked.map(|page| page.key), begun);
            let mut found = pages.iter().flatten().filter_map(|page| page.found);
            // Those that it has not looked at now are as it found them before.
            let is_left = || {
                let looked: BTreeSet<Key> = pages.iter().flatten().map(|page| page.key).collect();
                run.pages.iter().any(|(key, _)| !looked.contains(&key))
            };
            let is_wide = found.any(|by| is_wide(by.bits))
                || vcpu.seen(space, its).is_some_and(|seen| seen.is_wide) && is_left();
            if run.end() == end {
                let looked = pages.iter().flatten();
                let known = match (why < 2, known) {
                    (true, _) => Says::of(looked).map(Arc::new),
                    // It goes on in the same list, which is as long as the run.
                    (false, Some(to)) if to < end => {
                        vcpu.let_go(space, its);
                        run.says_with(to, looked)
                    }
                    _ => None,
                };
                if let Some(says) = &known {
                    run.note_says(says.clone());
                }
                let known = (known, is_wide);
                self.mark(number, &mut run, (cpu, &mut vcpu), space, known);
                return Asking::In;
            }
            // What it has walked to stands, but more has come.
            let before = vcpu.seen(space, its).map(|seen| seen.chances);
            let seen = Seen {
                to: Some(end),
                has: false,
                known: None,
                is_wide,
                chances: before.map_or_else(Chances::new, Chances::asked),
            };
            if is_wide {
                vcpu.wide.insert((space, its));
            }
            vcpu.sets.entry(space).or_default().insert(its, seen);
        }
        Asking::Gone
    }

    /// Gives vCPU `cpu` the marks again that a `TLBI` for a range took from it, of all runs that its tables lead to now. A kernel
    /// sends one when it goes to a program with other libraries in their place, and mostly the next program runs what the last but
    /// one ran. And it sends one to all vCPUs when a program ends, for all its addresses, where the others go on with the same
    /// libraries. One look at a table for each takes much less than a way out of translated code.
    ///
    /// Those that they don't lead to are for the next time, as the kernel goes back and forth. Those that nobody asked for in as many looks as
    /// they have [`CHANCES`] are passed by, until somebody comes to their code: then a gate asks.
    ///
    /// A kernel's libraries are a thousand runs and more, a tenth of a microsecond each. If the vCPU is [called](Walks::is_called) meanwhile,
    /// the rest is for its next way back.
    pub(crate) fn give_back(&self, cpu: usize, walks: &mut dyn Walks) {
        let begun = regret::now();
        self.gives_back(cpu, walks);
        if cfg!(feature = "counts") {
            self.vcpu(cpu).given_back[4] += regret::now() - begun;
        }
    }

    fn gives_back(&self, cpu: usize, walks: &mut dyn Walks) {
        let ((first, last), sets) = {
            let vcpu = &mut *self.vcpu(cpu);
            if !core::mem::take(&mut vcpu.is_taken) {
                return;
            }
            let Some(named) = vcpu.named.take() else {
                return;
            };
            vcpu.given_back[0] += 1;
            // What a program found for its ASID alone, no other one's walk says anything of.
            // What all programs have last, so that no more than its rest is left.
            (named, [vcpu.now, SpaceId::COMMON])
        };
        let (mut lost, mut looks) = (Vec::with_capacity(TOGETHER), Vec::with_capacity(TOGETHER));
        for space in sets {
            let mut from = Bound::Included((first, 0));
            loop {
                lost.clear();
                looks.clear();
                // Whether there may be more behind them.
                let mut goes_on = false;
                let (times, begun) = {
                    let vcpu = &mut *self.vcpu(cpu);
                    let known = vcpu.sets.get_mut(&space).into_iter();
                    let to = Bound::Included((last, u32::MAX));
                    let runs = known.flat_map(|known| known.runs.range_mut((from, to)));
                    let mut to_rest = Vec::new();
                    for (&its, seen) in runs {
                        let Some((end, says)) = &seen.known else {
                            continue;
                        };
                        if seen.has || seen.to.is_some() {
                            continue;
                        }
                        if !seen.chances.next() {
                            vcpu.given_back[3] += 1;
                            if seen.chances.is_over() {
                                to_rest.push(its);
                            }
                            continue;
                        }
                        lost.push((its, *end, seen.chances));
                        looks.push(Look::new(says));
                        if lost.len() == TOGETHER {
                            goes_on = true;
                            break;
                        }
                    }
                    if let Some(known) = vcpu.sets.get_mut(&space) {
                        to_rest.into_iter().for_each(|its| known.let_rest(its));
                    }
                    (vcpu.times, self.begun())
                };
                let Some(&(behind, ..)) = lost.last() else {
                    break;
                };
                step();
                walks.compare(&mut looks);
                step();
                #[cfg(all(feature = "checks", not(test)))]
                for (&(its, end, _), look) in lost.iter().zip(&looks) {
                    if look.is_same == Some(true) {
                        self.look_over(its.1, end, &look.says, walks);
                    }
                }
                let (mut back, mut others) = (0, 0);
                for (&(its, end, chances), look) in lost.iter().zip(&looks) {
                    let Some(is_same) = look.is_same else {
                        // It stays for the way back.
                        others += 1;
                        continue;
                    };
                    let run = self.run(its.1).filter(|_| is_same);
                    let (who, says) = ((cpu, times, begun), &look.says);
                    let is_back =
                        |run| self.has_as_before(who, (space, its, chances), (run, end), says);
                    if run.is_some_and(is_back) {
                        back += 1;
                    } else {
                        let vcpu = &mut *self.vcpu(cpu);
                        if vcpu.times != times {
                            // Somebody made it forget meanwhile. What it kept is as good as before, for the next look.
                            vcpu.is_taken = true;
                            vcpu.named = with_part(vcpu.named, its.0);
                        } else {
                            self.not_again(vcpu, space, its);
                        }
                    }
                }
                let mut vcpu = self.vcpu(cpu);
                vcpu.given_back[1] += back;
                vcpu.given_back[2] += others;
                drop(vcpu);
                if !goes_on {
                    break;
                }
                from = Bound::Excluded(behind);
                if walks.is_called() {
                    let rest = if space == SpaceId::COMMON {
                        behind.0
                    } else {
                        first
                    };
                    let vcpu = &mut *self.vcpu(cpu);
                    vcpu.is_taken = true;
                    vcpu.named = with_part(with_part(vcpu.named, rest), last);
                    return;
                }
            }
        }
    }

    /// Leaves out what a vCPU has of a run whose mark it doesn't get again. Whoever asks looks at the pages, and the next time they
    /// are known.
    fn not_again(&self, vcpu: &mut Vcpu, space: SpaceId, its: Its) {
        // By now it may be the number of another run, which came off one that the vCPU has.
        if let Some(known) = vcpu.sets.get_mut(&space)
            && known.get(its).is_some_and(|seen| !seen.has)
        {
            known.remove(its);
        }
    }

    /// Gives the vCPU the mark if its last-level table says the same of the run as when somebody had looked at all the pages, and
    /// nothing came to the run's log since then: one walk and a look at some words side by side.
    ///
    /// A page is found by its entry, by the rights that the tables above leave, and by what the registers say of tables. All three are
    /// compared, so it doesn't matter whose walks they were.
    fn has_again(&self, cpu: usize, number: u32, walks: &mut dyn Walks) -> bool {
        let (space, its, chances, (times, begun), end, all) = {
            let Some(run) = self.run(number) else {
                return false;
            };
            let vcpu = self.vcpu(cpu);
            let (space, its) = (vcpu.space(run.whose), (run.whose.1, number));
            let seen = vcpu.seen(space, its);
            if seen.is_some_and(|seen| seen.has) {
                return true;
            }
            // The few that are left take less than all entries.
            if seen.is_some_and(|seen| run.has_rest(seen)) {
                return false;
            }
            // Its own first, which mostly is it.
            let known = seen.and_then(|seen| seen.known.as_ref());
            let own = known.filter(|known| known.0 == run.end());
            let own = own.map(|(_, says)| says);
            let others = run.says_now();
            let others = others.filter(|says| own.is_none_or(|own| !Arc::ptr_eq(own, says)));
            let mut says = own.into_iter().chain(others).cloned();
            let all: [_; TABLES + 1] = core::array::from_fn(|_| says.next());
            let chances = seen.map_or_else(Chances::new, |seen| seen.chances.asked());
            (
                space,
                its,
                chances,
                (vcpu.times, self.begun()),
                run.end(),
                all,
            )
        };
        step();
        let it = all.iter().flatten().find(|says| {
            let mut look = [Look::new(says)];
            walks.compare(&mut look);
            look[0].is_same == Some(true)
        });
        step();
        #[cfg(all(feature = "checks", not(test)))]
        it.into_iter()
            .for_each(|says| self.look_over(number, end, says, walks));
        let (Some(says), Some(run)) = (it, self.run(number)) else {
            return false;
        };
        // Somebody uses it.
        self.has_as_before((cpu, times, begun), (space, its, chances), (run, end), says)
    }

    /// Whoever's tables say this finds every page of the run, up to this end of its log: each by a walk. If the tables have changed since
    /// they were compared, it says nothing. Not in the tests here, which count the looks.
    #[cfg(all(feature = "checks", not(test)))]
    fn look_over(&self, number: u32, end: u64, says: &Arc<Says>, walks: &mut dyn Walks) {
        /// Of a larger run no more, as this comes at each way back.
        const WALKED: usize = 256;
        /// An entry may be another one for the walk alone, and be back for the comparison after it. One that is lost stays so.
        const AGAIN: usize = 8;
        let pages = |run: Guard<'_, Run>| -> Vec<Asked> {
            let all = run.pages.iter().filter(|_| run.end() == end);
            all.take(WALKED).map(|(key, _)| Asked::new(key)).collect()
        };
        let mut lost = None;
        for _ in 0..AGAIN {
            let mut found = self.run(number).map_or_else(Vec::new, pages);
            walks.look(&mut found);
            let mut again = [Look::new(says)];
            walks.compare(&mut again);
            let still = self.run(number).map_or_else(Vec::new, pages);
            let is_there = |key: Key| still.iter().any(|page| page.key == key);
            let its = found
                .iter()
                .find(|page| page.found.is_none() && is_there(page.key));
            lost = its.map(|page| page.key);
            if lost.is_none() || again[0].is_same != Some(true) {
                return;
            }
        }
        assert!(
            lost.is_none(),
            "the tables say what they said of run {number}, and don't lead to {lost:x?}"
        );
    }

    /// Gives the vCPU the mark if it was made to forget nothing since the [time](Vcpu::times) that is given, with what [had begun](Runs::begun) then, and the
    /// run's log ends where it did when a table said what the vCPU's says now.
    fn has_as_before(
        &self,
        (cpu, times, begun): (usize, u64, u64),
        (space, its, chances): (SpaceId, Its, Chances),
        (mut run, end): (Guard<'_, Run>, u64),
        says: &Arc<Says>,
    ) -> bool {
        let number = its.1;
        if run.held.len() >= run.many {
            self.sweep(number, &mut run);
        }
        let vcpu = &mut *self.vcpu(cpu);
        // Whoever made the vCPU forget since it looked may have left it this record. What it read before counts for nothing then.
        // And when the last page leaves, the log's end stays, and the number is free: a mark for it would be the next run's.
        // If the log goes on, it is another end, and with another run of this number, too.
        if vcpu.times != times || run.end() != end || run.pages.all.is_empty() {
            return false;
        }
        // The number may have been another run's when the vCPU made its record. That one's space and place are not this one's.
        if (vcpu.space(run.whose), run.whose.1) != (space, its.0) {
            return false;
        }
        vcpu.has_looked(space, run.pages.iter().map(|(key, _)| key), begun);
        let is_its = |seen: &&mut Seen| {
            let known = seen.known.as_ref();
            !seen.has && known.is_some_and(|known| known.0 == end && Arc::ptr_eq(&known.1, says))
        };
        let is_wide = says.is_wide();
        let known = vcpu.sets.get_mut(&space);
        if let Some(seen) = known.and_then(|known| known.wake(its)).filter(is_its)
            && !is_wide
        {
            (seen.has, seen.to, seen.chances) = (true, Some(end), chances);
            run.read = end;
            self.has_now(number, &mut run, (cpu, vcpu), space);
        } else {
            let known = (Some(says.clone()), is_wide);
            self.mark(number, &mut run, (cpu, vcpu), space, known);
            if let Some(seen) = vcpu.seen_mut(space, its) {
                seen.chances = chances;
            }
        }
        true
    }

    /// These spaces have found nothing any more of what is at these addresses: that of one vCPU, or of all. Whether one is in them, and
    /// may be in code by a mark that was taken, here or by somebody before.
    fn forget(
        &self,
        cpu: Option<usize>,
        spaces: &RangeInclusive<SpaceId>,
        va: &RangeInclusive<u64>,
        moments: &Moments,
    ) -> bool {
        let cpus = cpu.map_or(0..self.vcpus.len(), |cpu| cpu..cpu + 1);
        let mut any = false;
        for number in cpus {
            let vcpu = &mut *self.vcpu(number);
            any |= self.lose(number, vcpu, spaces, va, moments);
        }
        any
    }

    /// The same for all vCPUs, by a `TLBI` for these addresses in `spaces` or in every one, and for what all programs have in
    /// common in the tables of `parts`.
    fn forget_all(
        &self,
        spaces: Option<&RangeInclusive<SpaceId>>,
        va: &RangeInclusive<u64>,
        parts: &Range<u64>,
        moments: &Moments,
    ) {
        let programs = SpaceId::own(0, 0)..=SpaceId::own(u16::MAX, u8::MAX);
        let common = SpaceId::COMMON..=SpaceId::COMMON;
        let its = parts.start << TABLE..=(parts.end << TABLE).wrapping_sub(1);
        for number in 0..self.vcpus.len() {
            let vcpu = &mut *self.vcpu(number);
            self.lose(number, vcpu, spaces.unwrap_or(&programs), va, moments);
            if !parts.is_empty() {
                self.lose(number, vcpu, &common, &its, moments);
            }
        }
    }

    /// The same for one vCPU: whether it may be in code of one of the spaces.
    fn lose(
        &self,
        cpu: usize,
        vcpu: &mut Vcpu,
        spaces: &RangeInclusive<SpaceId>,
        va: &RangeInclusive<u64>,
        moments: &Moments,
    ) -> bool {
        let parts = part(*va.start())..=part(*va.end());
        let halves = halves(&parts).map(|half| half..=half);
        let is_range = *va != (0..=u64::MAX);
        vcpu.times += 1;
        while vcpu.lost.front().is_some_and(|&(at, _)| moments.passed(at)) {
            vcpu.lost.pop_front();
        }
        let may_be_in = spaces.contains(&vcpu.now) || spaces.end().is_always();
        let Vcpu {
            now,
            sets,
            lost,
            is_taken,
            named,
            ..
        } = vcpu;
        // When all their marks are taken. Those of its program and of the kernel are two lists.
        let mut lose = |gone: &mut Vec<u32>| {
            gone.sort_unstable();
            let at = moments.next();
            moments.lose(cpu, at);
            lost.push_back((at, core::mem::take(gone)));
        };
        let mut gone = Vec::new();
        for (&space, Known { runs, rest }) in sets.range_mut(spaces.clone()) {
            let is_in_use = space.is_always() || *now == space;
            // Of a whole program that is away, nothing is kept: a kernel may have had thousands.
            let may_come_back = is_range || is_in_use;
            let mut forget = |&(part, number): &Its, seen: &mut Seen| {
                if seen.has && is_in_use {
                    self.marks.take(cpu, number);
                    gone.push(number);
                    // In small pieces of memory, as a space may have many.
                    if gone.len() == PIECE {
                        lose(&mut gone);
                    }
                }
                if may_come_back && seen.known.is_some() {
                    // The kernel's are asked for as it goes on.
                    if space != SpaceId::GLOBAL {
                        *is_taken |= seen.has;
                        *named = with_part(*named, part);
                    }
                    (seen.has, seen.to) = (false, None);
                    return false;
                }
                true
            };
            // Only those that are named are looked at: a kernel says so of a part of what a vCPU has found again and again.
            for parts in halves.clone().chain([parts.clone()]) {
                let its = (*parts.start(), 0)..=(*parts.end(), u32::MAX);
                for _ in runs.extract_if(its.clone(), &mut forget) {}
                // Those have no mark, and what is known of them stays.
                if !may_come_back {
                    for _ in rest.extract_if(its, |_, _| true) {}
                }
            }
        }
        // Only these are looked at: a kernel may have had thousands of programs.
        for _ in sets.extract_if(spaces.clone(), |_, known| known.is_empty()) {}
        if !gone.is_empty() {
            lose(&mut gone);
        }
        may_be_in
    }

    /// How often one had to wait for the lock of a run, and for that of a vCPU.
    pub(crate) fn waited(&self) -> [u64; 2] {
        let runs = (0..MARKS).filter_map(|run| self.all.get(run as u32));
        [
            runs.map(Lock::waited).sum(),
            self.vcpus.iter().map(Lock::waited).sum(),
        ]
    }

    pub(crate) fn read(counts: &[AtomicU64; 2]) -> [u64; 2] {
        [0, 1].map(|at| counts[at].load(Ordering::Relaxed))
    }

    pub(crate) fn given_back(&self) -> [u64; 5] {
        let mut all = [0; 5];
        for cpu in 0..self.vcpus.len() {
            for (all, its) in all.iter_mut().zip(self.vcpu(cpu).given_back) {
                *all += its;
            }
        }
        all
    }

    /// How often a vCPU got a mark, and [`Tally::asks`](crate::Tally::asks).
    pub(crate) fn tally(&self) -> (u64, [(u64, u64); 4]) {
        let (mut marked, mut asks) = (0, [(0, 0); 4]);
        for cpu in 0..self.vcpus.len() {
            let vcpu = self.vcpu(cpu);
            marked += vcpu.marked;
            for (all, its) in asks.iter_mut().zip(vcpu.asks) {
                *all = (all.0 + its.0, all.1 + its.1);
            }
        }
        (marked, asks)
    }
}

impl Names {
    pub(crate) fn new(marks: Marks, waits: Waits) -> Names {
        Names {
            runs: Arc::new(Runs::new(marks, waits)),
            numbers: Numbers::new(room(MARKS)),
            at: BTreeMap::new(),
            common: BTreeSet::new(),
            mixed: BTreeSet::new(),
            count: 0,
            bytes: 0,
            split: [0; 2],
            followed: 0,
        }
    }

    /// Whether there is a number for another run.
    pub(crate) fn has_left(&self) -> bool {
        self.numbers.has_left()
    }

    pub(crate) fn give_back(&mut self, number: u32) {
        self.numbers.give(number);
    }

    /// Has only so many numbers left.
    #[cfg(test)]
    pub(crate) fn leave(&mut self, count: usize) {
        self.numbers.leave(count);
    }

    /// How many numbers are given.
    #[cfg(all(test, not(feature = "orders")))]
    pub(crate) fn taken(&self) -> usize {
        self.numbers.taken()
    }

    /// How many runs there are.
    #[cfg(test)]
    pub(crate) fn how_many(&self) -> usize {
        self.count
    }

    /// Bytes from the allocator, about.
    pub(crate) fn bytes(&self) -> usize {
        const OF_RUN: usize = 1024;
        self.bytes + self.count * OF_RUN
    }

    /// A run without pages, if there is a number for one.
    fn make(&mut self, whose: Whose) -> Option<u32> {
        let number = self.numbers.take()?;
        self.bytes += self.runs.all.make(number);
        let mut run = self.runs.run(number)?;
        // Whoever read the one that had the number before is behind this one's start.
        let first = run.end() + 1;
        *run = Run {
            whose,
            pages: Pages::new(whose.0),
            first,
            ..Run::new()
        };
        drop(run);
        self.at.entry(whose).or_default().push(number);
        self.count += 1;
        regret::filled(regret::Bound::Marked, self.count as u64, MARKS as u64);
        if whose.2 || whose.0.has(Ctx::EL1) {
            self.note_for_all(whose, number);
        }
        Some(number)
    }

    /// From now on a `TLBI` may be for this run whatever ASID it names.
    fn note_for_all(&mut self, (_, part, is_common): Whose, number: u32) {
        let all = if is_common {
            &mut self.common
        } else {
            &mut self.mixed
        };
        all.insert((part, number));
    }

    /// A page that is awake is gone, or asleep. True if the run is gone as well: its number is to be
    /// [given back](Names::give_back) once all were quiet.
    #[must_use]
    pub(crate) fn part(&mut self, number: u32, key: &Key, moments: &Moments) -> bool {
        let Some(mut run) = self.runs.run(number) else {
            return false;
        };
        run.pages.take(key);
        if !run.pages.all.is_empty() {
            return false;
        }
        self.runs.take(number, &mut run, moments, |_, _| true);
        self.runs.leave(number, run.whose);
        self.common.remove(&(run.whose.1, number));
        self.mixed.remove(&(run.whose.1, number));
        self.count -= 1;
        if let Some(numbers) = self.at.get_mut(&run.whose) {
            numbers.retain(|&other| other != number);
            if numbers.is_empty() {
                self.at.remove(&run.whose);
            }
        }
        true
    }
}

impl Cache {
    /// vCPU `cpu` goes to a space, whose marks are those that it has found there. It is in no translated code. That of EL0 it
    /// enters only by addresses from now on, and has emptied its return stack.
    pub fn go_to(&self, cpu: usize, space: SpaceId) {
        if let Some(runs) = &self.runs {
            runs.go_to(cpu, space);
        }
    }

    /// Whether a vCPU may enter a page that it has found by a walk, from now on. A change of its frame's bytes since `since`
    /// means no. `look` says of some pages whether its tables lead to them now.
    pub(crate) fn let_in(
        &self,
        inner: &mut Inner,
        cpu: usize,
        key: &Key,
        since: Moment,
        walks: &mut dyn Walks,
    ) -> bool {
        let Some(runs) = &self.runs else {
            let is_there = inner.pages.contains_key(key) && !inner.is_overtaken(key, since);
            if is_there {
                inner.wake(key);
            }
            return is_there;
        };
        // Each time round there are fewer pages beside it, or it goes to a run of which nobody had seen that the vCPU's table lacks
        // some, and that run is noted. So it ends, unless somebody writes the tables all the time. Then it gets a run of its own.
        for round in 0.. {
            let may_join = round < ROUNDS;
            if inner.is_overtaken(key, since) {
                return false;
            }
            let is_asleep = inner.pages.get(key).is_some_and(|page| page.asleep);
            let how = (None, may_join);
            if is_asleep && !matches!(self.join(inner, runs, cpu, key, how, walks), Turn::Again) {
                return false;
            }
            let Some(number) = inner.number(key) else {
                return false;
            };
            let mut parting = match inner.ask(runs, (cpu, number), Some(key), walks) {
                Asking::In => {
                    if let Some(code) = inner.code_at(key) {
                        code.is_used();
                    }
                    return true;
                }
                Asking::Apart(pages) => {
                    let parting = apart(runs, number, pages);
                    self.leaves(inner, runs, (key, may_join), parting, walks)
                }
                Asking::Alone if runs.is_forgotten(number) => {
                    match self.come_back(inner, runs, (cpu, key), number, how, walks) {
                        Turn::Part(parting) => Some(parting),
                        _ => None,
                    }
                }
                Asking::Alone => {
                    let alone = split(runs, number, Vec::from([*key]));
                    self.leaves(inner, runs, (key, may_join), alone, walks)
                }
                Asking::Own => {
                    // It comes to another run, and stays there, whoever finds it, until it sleeps again.
                    self.put_to_sleep(inner, *key);
                    None
                }
                _ => return false,
            };
            while let Some(others) = parting {
                parting = self.part_on(inner, others, walks);
            }
        }
        false
    }

    /// [`Cache::let_in`] with the cache's lock for one turn at a time, and none of the long walks in it: all others would wait for them.
    /// `said`: what [`Runs::ask`] has said of the page, for the run that it was of then. `tried`: the runs that the page can't come
    /// to, as the vCPU was asked for them.
    ///
    /// What was said without the lock may not be so any more. A run is parted all the same, by those pages that are still in it, as
    /// that is right at any time. That the vCPU has a run's mark is looked at again here.
    pub(crate) fn turn(
        &self,
        inner: &mut Inner,
        runs: &Runs,
        (cpu, key, since): (usize, &Key, Moment),
        said: Option<(u32, Asking)>,
        tried: &[u32],
        walks: &mut dyn Walks,
    ) -> Turn {
        let Some(page) = inner.pages.get(key) else {
            return Turn::Never;
        };
        if !page.asleep {
            let Some((number, said)) = said.filter(|said| page.number == Some(said.0)) else {
                return Turn::Again;
            };
            match said {
                Asking::Apart(pages) => {
                    let parting = apart(runs, number, pages);
                    if let Some(parting) = self.leaves(inner, runs, (key, true), parting, walks) {
                        return Turn::Part(parting);
                    }
                }
                Asking::Alone if !runs.is_forgotten(number) => {
                    let alone = split(runs, number, Vec::from([*key]));
                    if let Some(parting) = self.leaves(inner, runs, (key, true), alone, walks) {
                        return Turn::Part(parting);
                    }
                }
                Asking::Wider(pages) => inner.found_wider(runs, number, pages),
                Asking::Alone => {
                    let how = (Some(tried), true);
                    return self.come_back(inner, runs, (cpu, key), number, how, walks);
                }
                // It comes to another run at once, and stays there, whoever finds it, until it sleeps again. With the lock let go in
                // between, two vCPUs that find it by different mappings might take it from each other for ever.
                Asking::Own => self.put_to_sleep(inner, *key),
                Asking::In | Asking::Astray | Asking::Gone => {}
            }
        }
        let is_asleep = inner.pages.get(key).map(|page| page.asleep);
        match is_asleep {
            None => Turn::Never,
            Some(false) => Turn::Again,
            Some(true) => {
                if inner.changed.contains_key(&key.frame) || inner.recent.overtook(key, since) {
                    return Turn::Never;
                }
                self.join(inner, runs, cpu, key, (Some(tried), true), walks)
            }
        }
    }

    /// A vCPU finds a page of a run that nobody has the mark of, and none of the others that it has looked at. A kernel has taken the
    /// entries of the run away, as a program ended, and those of the next one with the same code come one by one. Those that have come are
    /// together in another run, or this is the first of them.
    ///
    /// It goes there awake, so that what leads to it and what it leads to stays linked: a large program has tens of
    /// thousands of links, and to make each again takes a way out of translated code.
    fn come_back(
        &self,
        inner: &mut Inner,
        runs: &Runs,
        (cpu, key): (usize, &Key),
        from: u32,
        (tried, may_join): (Option<&[u32]>, bool),
        walks: &mut dyn Walks,
    ) -> Turn {
        let Some(whose) = runs.run(from).map(|run| run.whose) else {
            return Turn::Again;
        };
        let alone = split(runs, from, Vec::from([*key]));
        let mut found = [Asked::new(*key)];
        walks.look(&mut found);
        let table = table_of(&found[0]);
        // Or it might go back and forth between two of them.
        if let Some(table) = table
            && let Some(mut run) = runs.run(from)
        {
            run.lacked = run.lacked.but(table, true);
        }
        match inner.run_for(
            runs,
            cpu,
            (whose, table.filter(|_| may_join)),
            (Some(from), tried),
            walks,
        ) {
            Comes::Look(numbers) => Turn::Look(numbers),
            // Unless the new one is for other mappings than this.
            Comes::New => match self.finds(inner, runs, (cpu, from), *key, walks) {
                Some(_) => {
                    let alone = self.leaves(inner, runs, (key, may_join), alone, walks);
                    alone.map_or(Turn::Again, Turn::Part)
                }
                None => Turn::Again,
            },
            Comes::Near(number) => alone.map_or(Turn::Again, |mut alone| {
                (alone.to, alone.joins) = (Some(number), true);
                Turn::Part(alone)
            }),
            Comes::To(number) => {
                alone.map_or(Turn::Again, |alone| Turn::Part(alone.found_by(cpu, number)))
            }
        }
    }

    /// Has vCPU `cpu` ask for some runs until it has the mark of one. The others are `tried`.
    pub(crate) fn ask_for_one(
        &self,
        runs: &Runs,
        cpu: usize,
        numbers: Vec<u32>,
        tried: &mut Vec<u32>,
        walks: &mut dyn Walks,
    ) {
        for number in numbers {
            loop {
                match runs.ask(cpu, number, None, walks) {
                    Asking::In => return,
                    Asking::Wider(pages) => {
                        self.inner.lock().found_wider(runs, number, pages);
                    }
                    _ => break,
                }
            }
            tried.push(number);
        }
    }

    /// A page wakes, if the vCPU's tables lead there, in a run that it has the mark of, or in a new one. Nobody else has found
    /// it. Never if they don't, or there is no number. With `tried` the vCPU isn't asked for runs here, but they are named.
    fn join(
        &self,
        inner: &mut Inner,
        runs: &Runs,
        cpu: usize,
        key: &Key,
        (tried, may_join): (Option<&[u32]>, bool),
        walks: &mut dyn Walks,
    ) -> Turn {
        let (times, begun) = (runs.vcpu(cpu).times, runs.begun());
        // The walk that counts: a `TLBI` for it was before this, and then the walk sees what is there now, or takes the mark.
        let mut found = [Asked::new(*key)];
        walks.look(&mut found);
        let Some(by) = found[0].found else {
            return Turn::Never;
        };
        let is_common = by.global && !key.ctx.has(Ctx::EL1);
        let whose = (key.ctx, addresses(key), is_common);
        let table = table_of(&found[0]).filter(|_| may_join);
        let number = match inner.run_for(runs, cpu, (whose, table), (None, tried), walks) {
            Comes::To(number) | Comes::Near(number) => number,
            Comes::Look(numbers) => return Turn::Look(numbers),
            Comes::New => {
                let number = inner.runs.as_mut().and_then(|names| names.make(whose));
                let Some(number) = number else {
                    return Turn::Never;
                };
                number
            }
        };
        let level = level(key.ctx);
        let Some(page) = inner.pages.get(key) else {
            return Turn::Never;
        };
        let (slots, idle) = (slots_of(&page.starts), self.moments.passed(page.slept));
        inner.found_by(key, by);
        inner.wake(key);
        let (Some(mut run), Some(page)) = (runs.run(number), inner.pages.get_mut(key)) else {
            return Turn::Never;
        };
        page.number = Some(number);
        let is_first = run.pages.all.is_empty();
        // If it was made to forget since the walk, it has to walk again as all others.
        let space = {
            let mut vcpu = runs.vcpu(cpu);
            let space = vcpu.space(whose);
            vcpu.let_go(space, (whose.1, number));
            let stands = vcpu.times == times;
            if stands && is_wide(by.bits) {
                vcpu.goes_wide(space, (whose.1, number));
            }
            stands.then_some(space)
        };
        let any = runs.take(number, &mut run, &self.moments, |other, _| {
            Some(other) != space.map(|space| (cpu, space))
        });
        let before = run.end();
        run.note(key, false);
        run.pages.put(key, by);
        let says = if is_first {
            Says::of(found.iter()).map(Arc::new)
        } else {
            run.says_with(before, found.iter())
        };
        if let Some(says) = says {
            run.note_says(says);
        }
        if any || !self.moments.passed(run.left) {
            run.left = self.moments.next();
        }
        {
            let vcpu = &mut *runs.vcpu(cpu);
            let space = vcpu.space(whose);
            let seen = vcpu.seen(space, (whose.1, number));
            let has = seen.is_some_and(|seen| seen.has);
            if vcpu.times == times && (has || is_first) {
                let is_wide = is_wide(by.bits) || has && seen.is_some_and(|seen| seen.is_wide);
                vcpu.has_looked(space, core::iter::once(*key), begun);
                runs.mark(number, &mut run, (cpu, vcpu), space, (None, is_wide));
            }
        }
        // Somebody may be in the run who has not found the page, or in the page since before it slept.
        let came = run.left.max(page.slept);
        if let Some(code) = inner.code_at(key) {
            code.set_came(came);
        }
        drop(run);
        for slot in slots {
            inner.placed.renumber(slot, number);
            if idle {
                inner.free_gates(level, slot);
            }
        }
        // Last: whoever sees it sees that the marks of the others are gone.
        if let Some(code) = inner.code_at(key) {
            code.set_run(number);
        }
        Turn::Again
    }

    /// What [`apart`] and [`split`] say, and to which run it goes. The vCPU's tables lead to `key`, so its table lacks either those that
    /// leave or those that stay. A run whose pages the same tables lack takes them. If there is none, but one for those that
    /// would stay, and these are few, they leave instead: each time a run was parted there would be one more of the same kind.
    fn leaves(
        &self,
        inner: &Inner,
        runs: &Runs,
        (key, may_join): (&Key, bool),
        parting: Option<Parting>,
        walks: &mut dyn Walks,
    ) -> Option<Parting> {
        let mut parting = parting?;
        if parting.sleeps || !may_join {
            return Some(parting);
        }
        let mut found = [Asked::new(*key)];
        walks.look(&mut found);
        let Some(table) = table_of(&found[0]) else {
            return Some(parting);
        };
        let lacks = !parting.pages.contains(key);
        let (whose, others) = {
            let run = runs.run(parting.from)?;
            let others = run.pages.all.len().saturating_sub(parting.pages.len());
            let its = run.pages.iter().map(|(key, _)| key);
            let its = its.filter(|key| others <= FEW && !parting.pages.contains(key));
            (run.whose, its.collect::<Vec<Key>>())
        };
        let numbers = inner.runs.as_ref()?.at.get(&whose)?;
        let takes = |lacked: Lacked, many: usize| {
            let mut newest = numbers.iter().rev().take(SEARCHED).copied();
            newest.find(|&to| {
                let run = runs.run(to).filter(|run| run.lacked.is_as(&lacked));
                let pages = run.map_or(0, |run| run.pages.all.len());
                to != parting.from && pages != 0 && pages + many <= most_pages(whose)
            })
        };
        let [mut leave, mut stay] = [lacks, !lacks].map(|lacks| parting.lacked.but(table, lacks));
        parting.to = takes(leave, parting.pages.len());
        if parting.to.is_none()
            && !others.is_empty()
            && let Some(to) = takes(stay, others.len())
        {
            (parting.to, parting.pages) = (Some(to), others);
            (leave, stay) = (stay, leave);
        }
        (parting.lacked, parting.joins) = (leave, parting.to.is_some());
        runs.run(parting.from)?.lacked = stay;
        Some(parting)
    }

    /// The first of some pages that leave a run together gets a run of its own, where the others [follow](Cache::part_on). Whoever has the
    /// mark has found all, so it has both from now on, and nobody has to let go.
    fn part_first(&self, inner: &mut Inner, key: Key, mut parting: Parting) -> Option<Parting> {
        let number = parting.from;
        let names = inner.runs.as_mut()?;
        let runs = names.runs.clone();
        let whose = {
            let run = runs.run(number)?;
            // The last one may as well stay.
            if run.pages.all.len() == 1 {
                return None;
            }
            run.whose
        };
        let Some(new) = names.make(whose) else {
            // Then they are for whoever finds them anew.
            for key in parting.pages.into_iter().chain([key]) {
                if inner.number(&key) == Some(number) {
                    self.put_to_sleep(inner, key);
                }
            }
            return None;
        };
        names.split[0] += 1;
        // As long as a gate asks for the old mark, that one is for this page too. Until the cache's lock is free nobody
        // asks for the new one, and nobody else has two of these locks.
        names.split[1] += 1;
        inner.renumber(&key, number, new);
        self.retire_regions(inner);
        inner.check_leaves(number, &key, &[], false);
        let (mut run, mut to) = (runs.run(number)?, runs.run(new)?);
        let by = run.pages.take(&key)?;
        to.pages.put(&key, by);
        if by.global
            && let Some(names) = &mut inner.runs
        {
            names.note_for_all(whose, new);
        }
        let mut vcpus = runs.each_vcpu(number);
        for &(cpu, space) in &run.held {
            let vcpu = vcpus.at(cpu);
            let seen = vcpu.seen(space, (whose.1, number));
            if let Some(seen) = seen.filter(|seen| seen.has) {
                let is_wide = seen.is_wide;
                runs.mark(new, &mut to, (cpu, vcpu), space, (None, is_wide));
            }
        }
        to.left = run.left.max(vcpus.left.1);
        to.lacked = parting.lacked;
        drop((vcpus, run, to));
        parting.to = Some(new);
        self.goes_on(inner, key, parting)
    }

    /// A page has left its run. What is returned are the others, if there are any.
    fn goes_on(&self, inner: &mut Inner, key: Key, mut parting: Parting) -> Option<Parting> {
        parting.gone.push(key);
        if !parting.pages.is_empty() {
            return Some(parting);
        }
        self.have_parted(inner, parting.gone);
        None
    }

    /// The vCPU has something else to do first. What has left stays where it is, and who asks next has the others leave.
    pub(crate) fn part_later(&self, inner: &mut Inner, parting: Parting) {
        self.have_parted(inner, parting.gone);
    }

    /// Pages have left their run together. Links from one to the other were made to go to gates, as nobody knew yet that the other would follow.
    fn have_parted(&self, inner: &mut Inner, gone: Vec<Key>) {
        if gone.len() > 1 {
            let moment = self.moments.next();
            for key in gone {
                inner.retired.push_back((moment, Retired::Parted(key)));
            }
        }
    }

    /// The next of some pages that [`split`] names leaves its run, for the one where the first of them went. What is returned are the
    /// others. Between two calls others may have the cache's lock: all is as it has to be after each.
    ///
    /// Others may have had the cache's lock, so either run may be marked for somebody who has not the other one's. Who has found the
    /// rest of the run that the page comes to, but not the page, loses that mark first. Who has found the page, but not the rest, may be in
    /// the page: until all were quiet nobody goes there straight from the rest, nor back.
    ///
    /// The page is of both runs while its number changes, so that nobody gets either mark without a look at it, and the old one
    /// [says so](Run::leaves).
    ///
    /// Neither number is another run's by now: the vCPU that has them part was not quiet since.
    ///
    /// If one comes back, the vCPU that has found it walks there again here, and keeps the other run's mark.
    pub(crate) fn part_on(
        &self,
        inner: &mut Inner,
        mut parting: Parting,
        walks: &mut dyn Walks,
    ) -> Option<Parting> {
        let Parting {
            from, to, finder, ..
        } = parting;
        let runs = self.runs.as_ref()?;
        let key = parting.next(runs)?;
        parting.pages.pop();
        if parting.sleeps {
            runs.aged[0].fetch_add(1, Ordering::Relaxed);
            self.put_to_sleep(inner, key);
            return Some(parting);
        }
        let Some(into) = to else {
            return self.part_first(inner, key, parting);
        };
        let finder = match finder {
            Some(cpu) => Some(self.finds(inner, runs, (cpu, from), key, walks)?),
            None => None,
        };
        let names = inner.runs.as_mut()?;
        let (by, whose, has_lost) = {
            let (mut run, mut to) = (runs.run(from)?, runs.run(into)?);
            // The last one may as well stay, and a run without pages is gone.
            if run.pages.all.len() == 1 || to.pages.all.is_empty() {
                drop((run, to));
                self.have_parted(inner, parting.gone);
                return None;
            }
            let by = *run.pages.get(&key)?;
            run.leaves = Some(key);
            to.followed += 1;
            let [its, other] = [from, into].map(|number| (run.whose.1, number));
            let mut finds = None;
            if let Some(finder) = &finder {
                let mut vcpu = runs.vcpu(finder.cpu);
                let space = vcpu.space(run.whose);
                vcpu.let_go(space, other);
                if vcpu.times == finder.times {
                    finds = Some((finder.cpu, space));
                    if finder.is_wide() {
                        vcpu.goes_wide(space, other);
                    }
                }
            }
            let has_lost = runs.take(into, &mut to, &self.moments, |set, vcpu| {
                let (_, space) = set;
                let seen = vcpu.seen(space, its);
                let keeps = finds == Some(set) || seen.is_some_and(|seen| seen.has);
                // The mapping may be of the page.
                if keeps && seen.is_some_and(|seen| seen.is_wide) {
                    vcpu.goes_wide(space, other);
                }
                !keeps
            });
            let before = to.end();
            to.note(&key, false);
            to.pages.put(&key, by);
            if let Some(finder) = &finder
                && let Some(says) = to.says_with(before, finder.found.iter())
            {
                to.note_says(says);
            }
            (by, run.whose, has_lost)
        };
        if by.global {
            names.note_for_all(whose, into);
        }
        names.split[1] += 1;
        names.followed += 1;
        inner.renumber(&key, from, into);
        self.retire_regions(inner);
        inner.check_leaves(from, &key, &[], false);
        let left = {
            let (mut run, mut to) = (runs.run(from)?, runs.run(into)?);
            run.pages.take(&key);
            run.leaves = None;
            if let Some(finder) = &finder {
                runs.keeps(finder, into, &mut to);
            }
            // They keep the mark that they came to the page by, and none tells a `TLBI` for it that they may be there.
            let (late, lost) = runs.having(from, &run, into);
            to.left = to.left.max(run.left).max(lost);
            if has_lost || !late.is_empty() {
                to.left = self.moments.next();
            }
            for cpu in late {
                self.moments.lose(cpu, to.left);
            }
            to.left
        };
        if !self.moments.passed(left)
            && let Some(code) = inner.code_at(&key)
        {
            code.set_came(code.came().max(left));
        }
        if (finder.is_some() || parting.joins)
            && let Some(code) = inner.code_at(&key)
        {
            // Those of the run that it leads to, and that lead to it, came one by one before it. If it was noted already, that is for a
            // moment that may be too early by now.
            code.set_bent(true);
            let came = code.came().max(left);
            inner.retired.push_back((came, Retired::Came(key)));
        }
        self.goes_on(inner, key, parting)
    }

    /// The vCPU walks to a page of a run, which is about to come to another. `None` if its tables don't lead there, or by a mapping
    /// that the page's run isn't for. Then the page sleeps, and wakes in one that is.
    fn finds(
        &self,
        inner: &mut Inner,
        runs: &Runs,
        (cpu, from): (usize, u32),
        key: Key,
        walks: &mut dyn Walks,
    ) -> Option<Finder> {
        let (times, begun) = (runs.vcpu(cpu).times, runs.begun());
        let mut found = [Asked::new(key)];
        walks.look(&mut found);
        let by = found[0].found?;
        let (is_common, its) = {
            let run = runs.run(from)?;
            (run.whose.2, *run.pages.get(&key)?)
        };
        if is_common != (by.global && !key.ctx.has(Ctx::EL1)) {
            self.put_to_sleep(inner, key);
            return None;
        }
        if by.bits > its.bits || by.global && !its.global {
            inner.found_wider(runs, from, Vec::from([(key, by)]));
        }
        Some(Finder {
            cpu,
            times,
            begun,
            found,
        })
    }

    /// Addresses mean something else now (`tlbi`), for all vCPUs, in these spaces and for all that is global, or in every
    /// one: whoever wants to go to the code there has to find it by a walk again. Whatever leads there stays.
    pub fn unmark(
        &self,
        spaces: Option<&RangeInclusive<SpaceId>>,
        va: RangeInclusive<u64>,
    ) -> Moment {
        self.unmark_by(None, spaces, va)
    }

    /// Whether a `TLBI` for these addresses has nothing to do here, as there is no code. It takes no lock. The tables were written before.
    #[must_use]
    pub fn has_none_at(&self, va: &RangeInclusive<u64>) -> bool {
        let runs = self.runs.as_ref();
        runs.is_some_and(|runs| self.parts.have_none(va, (&runs.wider, &self.moments)))
    }

    /// The same, but the vCPU that does the `TLBI` looks at once, with none of the cache's locks. If its tables still lead to all that is named,
    /// it goes on with its marks, and nobody has to wait for it. macOS has it so where a page was only to be told that it is in
    /// use: the fault writes the entry with its access flag, and names the page.
    ///
    /// Only the sender: whether another vCPU has the tables of a space in use, it knows alone.
    pub fn unmark_by(
        &self,
        mut sender: Option<Sender<'_>>,
        spaces: Option<&RangeInclusive<SpaceId>>,
        va: RangeInclusive<u64>,
    ) -> Moment {
        let Some(runs) = &self.runs else {
            return self.drop_mapping(va);
        };
        if self.has_none_at(&va) {
            return Moment::PAST;
        }
        runs.look_for_wider(&self.moments);
        let dropped = Dropped::Mapping(va.clone());
        if are_many(&va) {
            runs.aged[1].fetch_add(1, Ordering::Relaxed);
            // Before the cache's lock, so that one time with it is enough, unless there is more to do.
            runs.forget_all(spaces, &va, &forgotten_parts(&va), &self.moments);
            let mut inner = self.inner.lock();
            self.reclaim(&mut inner);
            let last = self.unmark_runs(inner, runs, spaces, &va, Some(va.clone()));
            return last.max(Moment::MARKED);
        }
        // The order model's `TLBI`s name few, and are to go both ways.
        let few = orders::few(FEW_PAGES);
        let mut last = Moment::PAST;
        let mut pages: Vec<(u32, Key)> = Vec::new();
        loop {
            let mut inner = self.inner.lock();
            // Or this list grows: nothing else asks for it while code only comes.
            self.reclaim(&mut inner);
            last = last.max(inner.last_retired(&dropped, &self.moments));
            let named = || inner.places.at(&va).chain(inner.places.within_wide(&va));
            if named().nth(few).is_some() {
                return last.max(self.unmark_runs(inner, runs, spaces, &va, None));
            }
            let has_code = named().next().is_some();
            pages.clear();
            pages.extend(named().filter_map(|key| Some((inner.number(&key)?, key))));
            drop(inner);
            runs.named[0].fetch_add(1, Ordering::Relaxed);
            if !has_code {
                runs.named[1].fetch_add(1, Ordering::Relaxed);
            }
            // Others have the cache's lock while this waits for the runs. A page may go to another run then, with the marks
            // that the old one has, or fall asleep, with somebody on the way into it. So it is looked for again.
            let mut has_moved = false;
            pages.sort_unstable();
            for pages in pages.chunk_by(|one, other| one.0 == other.0) {
                let Some(&(number, _)) = pages.first() else {
                    continue;
                };
                // Before the run's lock. If another `TLBI` comes between, it takes the mark, and this one gives none. Unless it is for
                // a mapping that is noted only then.
                let (noted, begun) = (runs.noted.load(Ordering::SeqCst), runs.begun());
                let found = sender.as_mut().and_then(|sender| {
                    let keys: Vec<Key> = pages.iter().map(|&(_, key)| key).collect();
                    runs.found_by(sender, number, &keys)
                });
                let Some(mut run) = runs.run(number) else {
                    has_moved = true;
                    continue;
                };
                let in_run = |&(_, key): &(u32, Key)| Some((key, run.pages.get(&key)?.global));
                let its: Vec<(Key, bool)> = pages.iter().filter_map(in_run).collect();
                has_moved |= its.len() < pages.len()
                    || run
                        .leaves
                        .is_some_and(|key| its.iter().any(|its| its.0 == key));
                if its.is_empty() {
                    continue;
                }
                let is_global = its.iter().any(|&(_, is_global)| is_global);
                let keys: Vec<Key> = its.into_iter().map(|(key, _)| key).collect();
                let is_noted = runs.noted.load(Ordering::SeqCst) != noted;
                // One that goes by a wide mapping now walks again, which notes that.
                let by_wide = |page: &Asked| page.found.is_some_and(|by| is_wide(by.bits));
                let stays = |page: &Asked| run.has_as(page) && !by_wide(page);
                let stand = found.map(|found| !is_noted && found.iter().all(stays));
                if let Some(stand) = stand {
                    runs.looked[usize::from(stand)].fetch_add(1, Ordering::Relaxed);
                }
                let stays = sender.as_ref().filter(|_| stand == Some(true));
                let stays = stays.map(|sender| (sender.cpu, begun));
                let pages = (&keys[..], is_global);
                runs.unmark(number, &mut run, pages, spaces, stays, &self.moments);
                // Not only of whom this took a mark: another `TLBI` may have done so a moment ago, with the vCPU still in the page.
                last = last.max(Moment::MARKED);
            }
            if !has_moved {
                return last;
            }
        }
    }

    /// The same for [many](are_many) addresses, or for those with many pages of code, most of them other programs' than the `TLBI` is for.
    /// A kernel names all of a program's addresses when that ends, and all programs are at much the same ones. So what each vCPU has found in
    /// these spaces is forgotten, for all pages of a run if one of them may be named, and pages are only looked at where any ASID's
    /// `TLBI` counts. Nor there, where the addresses are many: then the runs that all programs have in common are forgotten as well,
    /// of each table that has some of the addresses. It doesn't matter how many there are: macOS has thousands.
    ///
    /// That is work for many microseconds, so others have the cache's lock meanwhile. Then a page may be found by a mapping that is
    /// larger than those before, some pages may get a run of their own, with the marks of the old one, or a page falls asleep.
    /// Whoever does that has the cache's lock, so it is seen when this has it again, and what is new is gone through as well.
    fn unmark_runs<'a>(
        &'a self,
        mut inner: Guard<'a, Inner>,
        runs: &Runs,
        spaces: Option<&RangeInclusive<SpaceId>>,
        va: &RangeInclusive<u64>,
        mut forgotten: Option<RangeInclusive<u64>>,
    ) -> Moment {
        let mut last = Moment::PAST;
        // How many pages had followed others to each.
        let mut done: BTreeMap<u32, u64> = BTreeMap::new();
        let mut followed = 0;
        loop {
            let wide = inner.places.widened(va.clone());
            let Some(names) = &mut inner.runs else {
                return last;
            };
            // A page may have come from one of the others to one that was gone through before, with the marks that both had.
            if core::mem::replace(&mut followed, names.followed) != names.followed {
                done.retain(|&number, had| {
                    runs.run(number).is_some_and(|run| run.followed == *had)
                });
            }
            let parts = part(*wide.start())..=part(*wide.end());
            let halves = halves(&parts).map(|half| half..=half);
            let mixed = halves.chain([parts.clone()]);
            let mixed =
                mixed.flat_map(|at| names.mixed.range((*at.start(), 0)..=(*at.end(), u32::MAX)));
            let forgets = forgotten_parts(va);
            // Those before them and behind, that some page is found in by a large mapping, or all if none are forgotten.
            let beside = [
                (*parts.start(), 0)..(forgets.start, 0),
                (forgets.end, 0)..(parts.end() + 1, 0),
            ];
            let common = beside.into_iter().filter(|at| at.start < at.end);
            let common = common.flat_map(|at| names.common.range(at));
            let its = mixed.chain(common).map(|&(_, number)| number);
            let new: Vec<u32> = its.filter(|number| !done.contains_key(number)).collect();
            if new.is_empty() && forgotten.as_ref() == Some(&wide) {
                // A page that fell asleep meanwhile is in no run, and somebody may be on the way into it.
                return last.max(inner.last_retired(&Dropped::Mapping(va.clone()), &self.moments));
            }
            drop(inner);
            if forgotten.as_ref() != Some(&wide) {
                // First, so that a walk from before counts for nothing by the time that this has the cache's lock again.
                last = last.max(Moment::MARKED);
                runs.forget_all(spaces, &wide, &forgets, &self.moments);
                forgotten = Some(wide.clone());
            }
            for &number in &new {
                let Some(mut run) = runs.run(number) else {
                    continue;
                };
                done.insert(number, run.followed);
                let (pages, is_global) = run.pages.name(va, &wide);
                if !pages.is_empty() {
                    let pages = (&pages[..], is_global);
                    runs.unmark(number, &mut run, pages, spaces, None, &self.moments);
                }
            }
            inner = self.inner.lock();
        }
    }

    /// Without marks nobody knows who has found what: the pages are for whoever finds them again.
    fn drop_mapping(&self, va: RangeInclusive<u64>) -> Moment {
        let at = (va.start() & !(PAGE - 1), *va.end());
        self.drop_pages(&Dropped::Mapping(va), |inner, after| {
            inner.places.next(at, after)
        })
    }

    /// These spaces mean something else now, or a part of them: for all vCPUs, or for one that has done a `TLBI` for itself
    /// alone, or whose registers say something else of tables. It finds each page of code there again by a walk before it enters it.
    pub fn forget(
        &self,
        cpu: Option<usize>,
        spaces: RangeInclusive<SpaceId>,
        va: RangeInclusive<u64>,
    ) -> Moment {
        let Some(runs) = &self.runs else {
            return self.drop_mapping(va);
        };
        // Runs are looked at as a whole, which are as large as most of the larger mappings. A half of all addresses has each
        // mapping as a whole. Whoever notes a page's mapping after this walks again then, and so finds what is there now.
        let va = if around(&va, WIDEST) == va {
            va
        } else {
            self.inner.lock().places.widened(va)
        };
        if runs.forget(cpu, &spaces, &va, &self.moments) {
            Moment::MARKED
        } else {
            Moment::PAST
        }
    }
}

/// A page of code, and by which mapping a vCPU's own tables lead there, if they do.
#[derive(Clone, Copy, Debug)]
pub struct Asked {
    pub key: Key,
    pub found: Option<Mapping>,
    /// The very word that it was found by. Without it a vCPU doesn't know the run again.
    pub entry: Option<Said>,
}

impl Asked {
    /// It was found, for one ASID alone.
    fn is_own(&self) -> bool {
        self.found.is_some_and(|by| !by.global)
    }

    /// Nobody has looked yet.
    #[must_use]
    pub const fn new(key: Key) -> Asked {
        Asked {
            key,
            found: None,
            entry: None,
        }
    }
}

/// The first and the last of some addresses' parts, and of one more.
fn with_part(parts: Option<(u64, u64)>, part: u64) -> Option<(u64, u64)> {
    let (first, last) = parts.unwrap_or((part, part));
    Some((first.min(part), last.max(part)))
}

/// What a `TLBI` may name to have a page of code found again: any address of the mapping, and any ASID if it is global.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub global: bool,
    /// `1 << bits` bytes, at a multiple of that.
    pub bits: u32,
}

impl Mapping {
    /// A page of one ASID.
    pub const PAGE: Mapping = Mapping {
        global: false,
        bits: PAGE.ilog2(),
    };
}

impl Inner {
    /// Whether a page sleeps and its bytes, or what its address means, may have changed since: then who has found it may not wake it.
    fn is_overtaken(&self, key: &Key, since: Moment) -> bool {
        self.pages.get(key).is_some_and(|page| page.asleep)
            && (self.changed.contains_key(&key.frame) || self.recent.overtook(key, since))
    }

    /// As [`Runs::ask`]. Notes the larger mappings by which the vCPU has found pages. Whoever drops one looks for them under the
    /// cache's lock, so this is done with it, and then the vCPU walks again.
    fn ask(
        &mut self,
        runs: &Runs,
        (cpu, number): (usize, u32),
        key: Option<&Key>,
        walks: &mut dyn Walks,
    ) -> Asking {
        loop {
            let asking = runs.ask(cpu, number, key, walks);
            let Asking::Wider(pages) = asking else {
                return asking;
            };
            self.found_wider(runs, number, pages);
        }
    }

    /// Notes the larger mappings by which a vCPU has found pages of a run.
    fn found_wider(&mut self, runs: &Runs, number: u32, pages: Vec<(Key, Mapping)>) {
        for (key, by) in pages {
            self.found_by(&key, by);
            let Some(mut run) = runs.run(number) else {
                continue;
            };
            let whose = run.whose;
            if let Some(its) = run.pages.get_mut(&key) {
                its.bits = its.bits.max(by.bits);
                its.global |= by.global;
                step();
                runs.noted.fetch_add(1, Ordering::SeqCst);
                if by.global
                    && let Some(names) = &mut self.runs
                {
                    names.note_for_all(whose, number);
                }
            }
        }
    }

    /// The run that a page comes to: one that the vCPU has the mark of, or gets it, as it finds every page there, or a new
    /// one. With `tried` it isn't asked here, and those are left out, as is the run that the page is `from`.
    fn run_for(
        &mut self,
        runs: &Runs,
        cpu: usize,
        (whose, table): (Whose, Option<u64>),
        (from, tried): (Option<u32>, Option<&[u32]>),
        walks: &mut dyn Walks,
    ) -> Comes {
        let Some(names) = &self.runs else {
            return Comes::New;
        };
        let numbers = names.at.get(&whose).map_or(&[][..], Vec::as_slice);
        let most = most_pages(whose);
        // How many pages it has, if there is room for another.
        let pages = |number: &u32| {
            if from == Some(*number) {
                return None;
            }
            let run = runs.run(*number).filter(|run| run.whose == whose)?;
            Some(run.pages.all.len()).filter(|pages| *pages < most)
        };
        let marked: Vec<u32> = {
            let vcpu = runs.vcpu(cpu);
            let space = vcpu.space(whose);
            let its = vcpu.sets.get(&space).into_iter();
            let its = its.flat_map(|its| its.runs.range((whose.1, 0)..=(whose.1, u32::MAX)));
            let its = its.filter(|(_, seen)| seen.has);
            its.take(LOOKED_AT)
                .map(|(&(_, number), _)| number)
                .collect()
        };
        // The largest, or a page that comes back stays with some that have left the others.
        let of_marked = marked
            .iter()
            .filter_map(|number| Some((pages(number)?, *number)));
        if let Some((_, own)) = of_marked.max() {
            return Comes::To(own);
        }
        // If it is known of all that its table lacks their pages, it gets a new one. The vCPU may just have been refused the one that it goes
        // to near: then it parts that one next, and the page is with those that its table has. With a run of its own each such page
        // would stay by itself.
        let many = table.map_or(LOOKED_AT, |_| SEARCHED);
        let newest = numbers.iter().rev().take(many).filter_map(|number| {
            let run = runs.run(*number)?;
            let pages = run.pages.all.len();
            let has_room = run.whose == whose && pages < most && from != Some(*number);
            let may_have = table.is_none_or(|table| !run.lacked.has(table));
            (has_room && may_have).then_some((pages, *number))
        });
        let newest: Vec<(usize, u32)> = newest.collect();
        let mut nears = newest.clone();
        nears.retain(|(pages, _)| *pages != 0 && table.is_some());
        nears.sort_unstable();
        let newest = newest.into_iter().map(|(_, number)| number);
        let mut newest: Vec<u32> = newest.take(LOOKED_AT).collect();
        if let Some(tried) = tried {
            newest.retain(|number| !tried.contains(number));
            if !newest.is_empty() {
                return Comes::Look(newest);
            }
        }
        let may = |number: &u32| matches!(self.ask(runs, (cpu, *number), None, walks), Asking::In);
        let own = newest.into_iter().find(may).map(Comes::To);
        if let Some(own) = own {
            return own;
        }
        // A program that begins has no page of those that others have there by themselves. Its page would take the marks of such a run from
        // all of them, and leave it again.
        while let (Some((_, number)), Some(table)) = (nears.pop(), table) {
            let mut first: Vec<Asked> = runs.run(number).map_or_else(Vec::new, |run| {
                run.others(None, None).take(FEW).map(Asked::new).collect()
            });
            walks.look(&mut first);
            if first.iter().any(|page| page.found.is_some()) {
                return Comes::Near(number);
            }
            if let Some(mut run) = runs.run(number) {
                run.lacked = run.lacked.but(table, true);
            }
        }
        Comes::New
    }

    /// A page is gone, or asleep, and leaves its run. The last step, when nothing leads to its units any more, `gone` or not. Whoever walks
    /// gets the run's mark without the cache's lock, and as soon as the page isn't in it, a vCPU that has another one there does too.
    /// The run's number if it is to be [given back](Names::give_back) once all were quiet.
    pub(crate) fn leave(
        &mut self,
        number: u32,
        key: &Key,
        gone: &[Start],
        moments: &Moments,
    ) -> Option<u32> {
        self.check_leaves(number, key, gone, true);
        self.runs
            .as_mut()?
            .part(number, key, moments)
            .then_some(number)
    }

    /// Nothing in a run leads to a page's units, which are about to be of no run, or of another. What goes wrong if something does shows
    /// in one order of steps of some hundreds, or thousands. Here tests and `checks` see it each time. If it only comes to another run, and
    /// not `goes`, its gates ask for that one, so what leads to them may stay.
    fn check_leaves(&self, number: u32, key: &Key, gone: &[Start], goes: bool) {
        if !cfg!(any(test, feature = "checks")) {
            return;
        }
        let level = level(key.ctx);
        let page = self.pages.get(key);
        assert!(
            page.is_none_or(|page| page.regions.is_empty()),
            "a region has {key:x?} as it leaves the run"
        );
        let still = page.map_or(&[][..], |page| &page.starts);
        for start in gone.iter().chain(still) {
            let mut links = self.linked_to(start.slot);
            while let Some(exit) = self.next_linked(&mut links) {
                let is_straight = self.link_of(level, exit).is_some_and(Link::is_straight);
                if !is_straight && !goes {
                    continue;
                }
                let from = self.exit(level, exit).filter(|(slot, from, _)| {
                    from.key() != *key && self.placed.run(*slot) == Some(number)
                });
                assert!(
                    from.is_none(),
                    "a link leads to {key:x?} as it leaves the run: from {:x?}",
                    from.map(|(_, from, _)| from.key())
                );
            }
            if !goes {
                continue;
            }
            let (pc, host) = (key.pc(start.word()), self.host_of(level, start));
            assert!(
                !self.placed.knows(key.ctx, pc, host),
                "vCPUs may still find {pc:#x} of {key:x?} as it leaves the run"
            );
            if let Err(Gate(gate)) = start.way() {
                let way = self.code[level].area.run(gate);
                let leads = |(place, _)| self.tables[level].area.entry(place).host == way;
                assert!(
                    !self.table_places(key, pc).any(leads),
                    "a table leads to {pc:#x} of {key:x?} as it leaves the run"
                );
            }
        }
    }

    /// A page of a run, `from`, is another's now, `to`. Its gates ask for that one's mark, whoever comes by them, and links that went straight
    /// between the two runs go to gates. What vCPUs know of its units says which run they are of.
    ///
    /// The links are first. Whoever has found the pages of `to` may have its mark already, and come to the page without the cache's lock as
    /// soon as anything says that it is of that run: nothing may lead from there to pages that he hasn't found. Until then only those come
    /// who have the mark of `from`, for whom gates are as right as jumps.
    pub(crate) fn renumber(&mut self, key: &Key, from: u32, to: u32) {
        self.cut_regions(key);
        let level = level(key.ctx);
        // Few are left, as they went some at a time before.
        self.thin(key, usize::MAX, true);
        let Some(page) = self.pages.get(key) else {
            return;
        };
        for slot in slots_of(&page.starts) {
            for exit in self.exits_of(slot) {
                let link = self
                    .link_of(level, exit)
                    .filter(|link| link.is_straight() && self.placed.run(link.to()) == Some(from));
                // Its own units are still of `from` too.
                if link.is_some_and(|link| self.placed.of(link.to()).key() != *key) {
                    self.bend(level, exit);
                }
            }
        }
        // They may have got gates just now.
        let Some(page) = self.pages.get_mut(key) else {
            return;
        };
        page.number = Some(to);
        if let Some(code) = self.records.code(page.code) {
            code.set_run(to);
        }
        let starts = page.starts.to_vec();
        if let Some(gates) = self.gates[level] {
            for start in &starts {
                if let Err(Gate(gate)) = start.way() {
                    let (at, bytes) = ask_for(gate, gates.marks + to);
                    self.code[level].area.store(at, bytes);
                    self.fresh.wrote();
                }
            }
        }
        for slot in slots_of(&starts) {
            // Whoever finds it by an old entry has either mark, or none.
            self.placed.renumber(slot, to);
        }
    }

    /// Gives back a unit's gates, that nobody can be at.
    pub(crate) fn free_gates(&mut self, level: usize, slot: u32) {
        let blocks: Vec<u32> = self.blocks(level, slot).collect();
        self.placed[slot].gates = NONE;
        self.placed[slot].front = Front::None;
        for block in blocks {
            self.code[level].space.give(block, Block::LEN);
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use crate::tests::{A, Bench, bench_of, comes, ended, image, key, marking_in, only, piece};

    /// How often this thread takes a vCPU's lock before another vCPU does something, once, and what that is.
    type Meanwhile = (usize, Box<dyn FnOnce()>);

    std::thread_local! {
        static MEANWHILE: RefCell<Option<Meanwhile>> = const { RefCell::new(None) };
    }

    pub(super) fn meanwhile() {
        let is_due = |its: &mut Meanwhile| {
            let is_due = its.0 == 0;
            its.0 = its.0.saturating_sub(1);
            is_due
        };
        let act = MEANWHILE.with_borrow_mut(|its| its.take_if(is_due));
        if let Some((_, act)) = act {
            act();
        }
    }

    /// A page comes to a vCPU's run by a mapping of 1 GiB: a new one, or one that comes back. At each place where another vCPU can get in
    /// between, a `TLBI` for something else sees that this one goes by no such mapping yet. The next `TLBI` names another part of it.
    #[test]
    fn a_vcpu_that_keeps_its_mark_as_a_page_comes_by_a_large_mapping_loses_it_by_every_address_of_that()
     {
        for comes_back in [false, true] {
            let mut open = 0;
            for before in 0.. {
                let (b, marks) = marking_in(bench_of(1 << 18));
                let b = Rc::new(b);
                let keys = if comes_back {
                    ended(&b).0
                } else {
                    let keys = vec![key(1, A), key(2, A + (1 << 14))];
                    b.place(keys[0], &piece(0, 0)).unwrap();
                    keys
                };
                assert!(comes(&b, 0, &keys, 0).is_some());
                if !comes_back {
                    let (now, unit) = (b.cache.now(), image(&piece(0, 0)));
                    b.cache.place(keys[1], now, None, &unit, &b.at).unwrap();
                }
                let other: Rc<Bench> = b.clone();
                let act = move || {
                    let runs = other.cache.runs.as_ref().unwrap();
                    runs.look_for_wider(&other.cache.moments);
                };
                MEANWHILE.set(Some((before, Box::new(act))));
                let by = |pages: &mut [Asked]| {
                    for page in pages {
                        page.found = (page.key <= keys[1]).then_some(Mapping {
                            bits: 30,
                            ..Mapping::PAGE
                        });
                    }
                };
                let found = b.cache.find(0, &keys[1], 0, b.cache.now(), by);
                let is_through = MEANWHILE.take().is_some();
                assert!(found.is_some());
                let run = b.cache.inner.lock().number(&keys[1]).unwrap() as usize;
                let has = || marks[0][run].load(Ordering::SeqCst) != 0;
                open += usize::from(has());
                // Whoever was there by such a mapping before is there no more.
                (0..3).for_each(|cpu| b.cache.quiet(cpu));
                let elsewhere = A + (1 << 29);
                b.cache.unmark(Some(&only(5)), elsewhere..=elsewhere);
                assert!(!has(), "{comes_back}, {before}");
                if is_through {
                    break;
                }
            }
            assert!(open > 0);
        }
    }

    /// A page comes to a run that nobody has the mark of, and leaves it before anybody has read of it. Another comes to its address, and
    /// then the first one again, by another program's table.
    #[test]
    fn a_table_that_leads_elsewhere_says_nothing_of_a_run_that_an_old_page_came_back_to() {
        let mut run = Run::new();
        let come = |run: &mut Run, table: u64, frame: u64| {
            let mut page = Asked::new(key(frame, A));
            page.found = Some(Mapping::PAGE);
            page.entry = Some(Said {
                table,
                means: 0,
                at: 0,
                says: frame,
            });
            let before = run.end();
            run.note(&page.key, false);
            run.pages.put(&page.key, Mapping::PAGE);
            let says = match run.says_with(before, [page].iter()) {
                None if table == 1 => Says::of([page].iter()).map(Arc::new),
                says => says,
            };
            says.into_iter().for_each(|says| run.note_says(says));
        };
        come(&mut run, 1, 1);
        run.pages.take(&key(1, A));
        come(&mut run, 1, 2);
        assert_eq!(run.says_now().count(), 1);
        come(&mut run, 2, 1);
        assert_eq!(run.says_now().count(), 0);
    }

    /// Two pages are at one address, as the table leads elsewhere now, and the new one leaves while a vCPU looks at it.
    #[test]
    fn a_page_that_left_meanwhile_says_nothing_of_the_one_that_stays() {
        let asked = |frame: u64| {
            let mut page = Asked::new(key(frame, A));
            page.found = Some(Mapping::PAGE);
            page.entry = Some(Said {
                table: 1,
                means: 0,
                at: 0,
                says: frame,
            });
            page
        };
        let (old, new) = (asked(1), asked(2));
        let mut run = Run::new();
        run.note(&old.key, false);
        run.pages.put(&old.key, Mapping::PAGE);
        let says = Says::of([old].iter()).map(Arc::new);
        says.into_iter().for_each(|says| run.note_says(says));
        let before = run.end();
        run.note(&new.key, false);
        let says = run.says_with(before, [new].iter());
        let words = says.iter().flat_map(|says| says.tables.iter());
        let mut words = words.flat_map(|table| table.entries().iter());
        assert!(words.all(|&(_, says)| says == 1));
    }

    /// However many pages a run has, no list of them is longer: the kernel's may have 65,536, which would be 4.5 MiB in one.
    #[test]
    fn a_vcpu_looks_at_a_run_by_lists_of_a_piece_at_most() {
        let key = |n| Key {
            frame: n << 14,
            va_page: n << 14,
            ctx: Ctx::default(),
        };
        let pages = 3 * PIECE + 5;
        for (begins, first) in [(true, [1, few(), PIECE]), (false, [PIECE; 3])] {
            let lists = in_pieces((0..pages as u64).map(key), begins);
            assert!(lists.iter().map(Vec::len).take(3).eq(first));
            assert!(lists.iter().all(|list| list.len() <= PIECE));
            let all = lists.iter().flatten().map(|page| page.key);
            assert!(all.eq((0..pages as u64).map(key)));
        }
    }

    #[test]
    fn a_run_forgets_the_table_that_was_seen_first() {
        let of = |tables: &[u64]| {
            let all = tables.iter();
            all.fold(Lacked::NONE, |all, &table| all.but(table, true))
        };
        assert!(of(&[9, 1]).is_as(&of(&[1, 9])) && !of(&[9, 1]).is_as(&of(&[9])));
        assert!(of(&[9, 1, 2, 3, 4]).is_as(&of(&[1, 2, 3, 4])));
        let again = of(&[9, 1, 2, 9, 3, 4]);
        assert!(again.is_as(&of(&[2, 9, 3, 4])), "it was seen again");
        assert!(again.but(9, false).is_as(&of(&[2, 3, 4])));
        assert!(again.but(7, false).is_as(&again));
        assert!(of(&[5]).but(5, false).is_as(&Lacked::NONE));
    }
}
