//! Translated code in memory (docs/interfaces.md, section 7): units are placed, found, linked to one
//! another and dropped, and their space is used again once no vCPU can be in it.
//!
//! How a vCPU uses it, in the order that keeps rules 3 to 6 of section 9:
//!
//! 1. [`Cache::look_up`]: where translated code would go by itself, the vCPU can go as it is. If that
//!    finds nothing, [`Cache::now`], then walk the ARM page tables and copy the page, then
//!    [`Cache::find`]; if there is nothing, translate and [`Cache::place`]. If a drop overtook the
//!    copy, start again. If there is no room, [`Cache::make_room`], and wait until it has passed.
//! 2. [`Cache::enter`] or [`Cache::link`], so that translated code gets there by itself next time.
//! 3. When asked, leave translated code, empty the return stacks and call [`Cache::quiet`]. From
//!    then on it uses nothing it had from the cache before: no address, [`Found`] or [`ExitId`], and a
//!    [`Table`] only if [`Cache::tables_dropped`] says that none was dropped.
//! 4. Each time it goes into translated code and knows where, [`Cache::go_in`]: that also has the CPU forget what it had fetched
//!    of code that another one has written since (`fresh`).
//!
//! The locks inside are held with interrupts off in the monitor: its caller sees to that.
//! Hot paths are [`Cache::look_up`], [`Cache::origin`] and [`Cache::behind`], which take no lock, [`Cache::find`],
//! [`Cache::follow`] and [`Cache::follow_in`], which don't wait for one where the page is awake (`pages`), and
//! [`Cache::link`], [`Cache::enter`], and a drop that finds nothing, as nearly every one does. None of them allocates, and
//! those that take the lock hold it for a few reads and writes. Whatever has more to do gives the lock up after each page's units, so that others get it.
#![no_std]
extern crate alloc;

mod area;
#[cfg(all(test, not(feature = "orders")))]
mod books;
mod breaks;
#[cfg(feature = "checks")]
mod checks;
mod chunks;
mod extents;
mod frames;
mod fresh;
mod guesses;
mod leads;
mod lines;
mod links;
mod listed;
mod lock;
mod look;
mod marks;
// Its room for notes is so small that chunks of another size leave it nothing to do.
#[cfg(all(test, not(feature = "orders")))]
mod model;
mod moments;
#[cfg(feature = "orders")]
pub mod orders;
#[cfg(not(feature = "orders"))]
mod orders;
mod pages;
mod parts;
mod placed;
mod queue;
mod regions;
mod runs;
mod soon;
mod stops;
pub mod store;
mod stretch;
#[cfg(test)]
mod tests;
mod trial;
mod ways;
mod x86;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::{Bound, RangeInclusive};
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};

use regret::locks::{self, Longest};
use unit::{Ctx, JMP, Row, Stub, Words};

pub use area::{Area, Entry};
use area::{Entries, Room, Space};
pub use breaks::BREAKPOINTS;
use breaks::Breaks;
#[cfg(feature = "checks")]
pub use checks::{Flaw, Marked, Other, Place};
use frames::{Absent, Frames};
use fresh::Fresh;
pub use guesses::SiteId;
use guesses::Sites;
pub use image::maps::Homes;
pub use image::source::is_read_again;
use image::{GRAIN, Notes, View};
pub use image::{Image, PAGE, REGION_PAGES};
pub use leads::Lead;
pub use lines::{LINE, Lines};
use links::{Link, Links, Straightened, displacement_of};
use listed::listed;
pub use lock::Waits;
use lock::{Guard, Line, Lock};
use marks::Marks;
pub use marks::{MARKS, MarkSet};
pub use moments::Moment;
use moments::{Dropped, Moments, Recent};
use pages::{Code, Gate, Number, Pages, Start, Starts};
use parts::{Counted, Parts};
use placed::{Left, Placed, Units};
use queue::Queue;
use regions::{Cut, Region};
pub use runs::{Asked, Look, Mapping, OfTable, Said, Says, Sender, Walks};
use runs::{Asking, Looks, Names, Runs, Turn};
pub use soon::Soon;
use soon::Went;
use stops::Stops;
use store::PageDigest;
use trial::Trial;
pub use ways::{Rests, Round};
pub use x86::GATE_SHUT;
use x86::{
    EXIT_CALL, EXIT_LEN, EXIT_WORD, FRONT, FRONT_GATE_LEN, GATE_LEN, GATE_OPCODE, REGION_FRONT,
    REGION_OPCODE, SHUT_JMP, SHUT_LEN, SHUT_OPCODE, behind_gate, beside_region, displacement,
    front_gate, gate_to, region_gates, relocate, write_exit,
};

/// Whether this build does more than what users get: it compares each unit that it makes with what it was made of, and asks at each
/// step who takes the next one. Cargo builds a benchmark with all that any test of the workspace asks for, so each asks this first.
#[must_use]
pub fn is_for_tests() -> bool {
    cfg!(any(
        debug_assertions,
        feature = "checks",
        feature = "orders"
    ))
}

/// The name of a page of ARM code by its physical address `at` and how many words it has: [`PAGE`] or 4 KiB of them. A larger page may
/// begin where a smaller one does, for a kernel that joins pages and splits them again. Its code goes on behind the smaller one's
/// end, where the next page is another now. So the two are different frames.
#[must_use]
pub const fn frame(at: u64, words: usize) -> u64 {
    let len = words as u64 * 4;
    let is_small = if len < PAGE { 1 } else { 0 };
    at & !(len - 1) | is_small
}

/// What a unit was translated from: a frame, mapped at an address, in a context. All programs that have that there have the same
/// units, and each vCPU finds them by a walk of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    /// The page, as [`frame`] names it.
    pub frame: u64,
    /// The address it is mapped at.
    pub va_page: u64,
    pub ctx: Ctx,
}

impl Key {
    /// The ARM physical address of a word of the page.
    #[must_use]
    pub const fn at(&self, word: u32) -> u64 {
        (self.frame & !3) + word as u64 * 4
    }

    /// The ARM address of a word of the page.
    #[must_use]
    pub const fn pc(&self, word: u32) -> u64 {
        self.va_page.wrapping_add(word as u64 * 4)
    }
}

/// A placed unit. It never names another one, even after its own is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct UnitId {
    slot: u32,
    generation: u32,
}

/// An entry of a placed unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    pub unit: UnitId,
    /// The ARM address.
    pub pc: u64,
    /// Its code, for a vCPU that may enter the page. [`Cache::enter`] and [`Cache::link`] send others by a gate.
    pub host: u64,
}

/// The code of a word that a vCPU comes back to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WayBack {
    Entry(Found),
    /// No unit begins there.
    Near(Near),
}

/// The last entries of a page before a word, the last one first: one of these units may go on to the word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Near {
    /// The page's, as long as it has this `life`.
    number: Number,
    life: u32,
    entries: [Option<Found>; 4],
}

/// A row in the middle of a unit, by the entry that it was found by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Middle {
    /// As in [`Near`].
    number: Number,
    life: u32,
    /// The unit, and a word that it is entered at.
    unit: UnitId,
    word: u32,
    /// The host address of the row's first byte.
    pub start: u64,
}

/// What there is to know of a stop in a [region](unit::Unit::is_region).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InRegion {
    /// The address of the region's first page.
    pub first: u64,
    /// [`unit::RegisterMap::made`] of the row.
    pub made: Vec<(u8, unit::Made)>,
}

/// What the code at a host address was made from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub unit: UnitId,
    /// The page that the row's instruction is in.
    pub key: Key,
    /// Its word is counted as the unit counts them: through all of its pages, if it has some.
    pub row: Row,
    /// The host address of the row's first byte.
    pub start: u64,
    /// Where the registers are at the row's start; `None`: where the plan puts them.
    pub map: Option<Homes>,
    /// [`unit::Unit::low`]: a vCPU that goes on at the row's start has zeros there.
    pub low: [u32; 2],
    /// If the unit is a [region](unit::Unit::is_region): whoever has taken the registers from there goes on in other code.
    pub region: Option<InRegion>,
    /// The ARM instruction's address, and its word if the unit has it. `None` for most loads and stores, whose word is
    /// [read again](image::source::is_read_again), and for integer arithmetic and branches, which are always done by their code.
    pub pc: u64,
    pub instruction: Option<u32>,
}

impl Origin {
    /// Where a vCPU that left the row at `host` for a fault goes on once that is mended: at its start, as the registers of
    /// then are not all that the row has made (the upper halves of `ymm` are lost). But behind what is done only once, as a
    /// store that others may have seen, it goes on where it was, and there nothing needs them.
    #[must_use]
    pub fn mended(&self, host: u64) -> u64 {
        if host.wrapping_sub(self.start) < self.row.commit.into() {
            self.start
        } else {
            host
        }
    }
}

/// An exit of a placed unit: the address behind the call of its stub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct ExitId(pub u64);

/// A lookup table, for `lookup` and `lookup_mask`. The entry of an ARM address `pc` is `pc << 2 &
/// mask` bytes from `at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    pub at: u64,
    pub mask: u64,
    /// The same of the second table ([`Cache::backed`]), whose entries are at [`second_offset`]. Without one, the first entry of the
    /// first table stands for it.
    pub second: u64,
    pub second_mask: u64,
    ctx: Ctx,
}

impl Table {
    /// What it was asked for.
    #[must_use]
    pub const fn ctx(&self) -> Ctx {
        self.ctx
    }
}

/// What comes of asking for a lookup table: [`Cache::begin_table`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookups {
    There(Table),
    /// A part of one more was made.
    Unfinished,
    /// There is no memory for one before others go: [`Cache::drop_table`].
    Full,
}

/// Where the entry of an ARM address is in the second table of a context ([`Cache::backed`]), in bytes. Higher bits of the address
/// count as well: what has one place in the first table is apart here.
#[must_use]
pub const fn second_offset(pc: u64, mask: u64) -> u64 {
    (pc ^ pc >> 18) << 2 & mask
}

/// The lookup table of a context. There are so few that each drop clears them all.
struct Lookup {
    ctx: Ctx,
    /// Offset in the area.
    at: u32,
    /// Which of all the times that a table was asked for was the last one for it.
    asked: u64,
}

/// Why a unit was not placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceError {
    /// The page was dropped after `since`: copy it again and translate it again.
    Overtaken,
    /// There is no room, though everything that could be used again was: for so many bytes of code in one piece, or if none, for what is
    /// kept beside it.
    Full(u32),
    /// So much waits to be freed that this one had better take the interrupts that came, and then ask again.
    Later,
    /// A stub or function is unknown, or further than 2 GiB from the code.
    OutOfReach,
    /// It has words of other pages than those that it is placed for. Or, of a [region](Cache::place_region): one of its pages is asleep,
    /// there is no unit for the word where it is entered, or nobody has marks.
    Alone,
}

/// Where units find the runtime. EL0's and EL1's code each have addresses of their own.
pub trait Addresses {
    fn stub(&self, stub: Stub, ctx: Ctx) -> Option<u64>;
    fn known(&self, id: u32, ctx: Ctx) -> Option<u64>;
    /// For a cache that is [`Cache::marking`].
    fn gates(&self, _ctx: Ctx) -> Option<Gates> {
        None
    }
}

/// What gates need.
#[derive(Clone, Copy, Debug)]
pub struct Gates {
    /// How far from the state register a vCPU's [`MarkSet`] is.
    pub marks: u32,
    /// [`Stub::Walk`].
    pub walk: u64,
}

impl Gates {
    /// How far all the marks are from the state register differs in the lower three bytes: a gate can be made to ask for another by one
    /// aligned store of four, though the fourth is on the other side of it.
    fn can_change(&self) -> bool {
        let last = self.marks.checked_add(MARKS as u32 - 1);
        last.is_some_and(|last| last >> 24 == self.marks >> 24)
    }
}

/// The memory for one exception level.
pub struct Level {
    pub code: Area,
    pub tables: Area,
}

/// Translated code, for every vCPU of a machine.
pub struct Cache {
    moments: Moments,
    /// The memory of the tables for EL0 and EL1. It lives as long as `inner`, which has the areas.
    entries: [Entries; 2],
    left: Left,
    /// How often lookup tables may have been taken from the vCPUs that have them.
    tables_dropped: Line<AtomicU64>,
    /// The last of [`Tally::links`].
    busy: AtomicU64,
    /// As [`Tally::returns`].
    returns: [AtomicU64; 4],
    /// What `inner` has names for, for those that don't take its lock.
    runs: Option<Arc<Runs>>,
    /// Where there is code, for a `TLBI`.
    parts: Parts,
    /// By [`Cache::lock_for`].
    put_off: PutOff,
    /// Something is to do for [`Cache::make_room_ahead`].
    is_short: AtomicBool,
    /// By [`Took`].
    longest: [Longest; 2],
    /// A vCPU without work makes some. One at a time does, as all of it takes the lock: more would stand in the way of those that have work.
    has_helper: AtomicBool,
    /// Frames that `inner` knows no tags of, and no change.
    not_tagged: Absent,
    not_split: Absent,
    none_made_room: Absent,
    not_written: Absent,
    not_changed: Absent,
    /// The pages, for whoever has no lock.
    records: Arc<Pages>,
    /// The memory of the code of EL0 and EL1, as `entries`, and what is free of it.
    codes: [Entries; 2],
    spaces: [Space; 2],
    /// Those of all units, which `inner` has as well.
    stops: Arc<Stops>,
    /// Who has yet to take in what code was written. `inner` says so when it has.
    fresh: Arc<Fresh>,
    /// On the heap, so that who makes a cache moves only a pointer about.
    inner: Box<Lock<Inner>>,
}

/// How often something was put off because the lock was taken, at a place by a hash of what it was for. A place knows what it counts,
/// and begins again for something else, so that only what comes again and again waits.
struct PutOff(Box<[AtomicU16]>);

impl PutOff {
    /// To wait for the lock takes as long as so many ways without it, or less.
    const MOST: u16 = 32;
    const PLACES: usize = 1 << 11;
    /// The bits of a count. The others are for a name.
    const COUNT: u16 = 0x3f;

    fn new() -> PutOff {
        PutOff((0..PutOff::PLACES).map(|_| AtomicU16::new(0)).collect())
    }

    /// Counts one more. Whether it was as often as it may be: then it begins again.
    fn is_enough(&self, what: u64) -> bool {
        let hash = what.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let times = &self.0[(hash >> (u64::BITS - PutOff::PLACES.ilog2())) as usize];
        let name = (hash >> 32) as u16 & !PutOff::COUNT;
        let had = times.load(Ordering::Relaxed);
        let is_its = had & !PutOff::COUNT == name;
        let before = if is_its { had & PutOff::COUNT } else { 0 };
        // If two count at once, one of them is not counted.
        let is_enough = before >= PutOff::MOST;
        let now = if is_enough { 0 } else { before + 1 };
        times.store(name | now, Ordering::Relaxed);
        is_enough
    }
}

struct Pool {
    space: Space,
    area: Area,
}

impl Pool {
    fn new(area: Area, waits: Waits) -> Pool {
        // SAFETY: nobody has anything of it yet, and whoever has a clone has the pool as well.
        let space = unsafe { area.space(waits) };
        Pool { space, area }
    }

    /// The bytes in use.
    fn taken(&self) -> u64 {
        u64::from(self.area.len()) - self.space.free()
    }
}

struct Inner {
    /// EL0's, EL1's.
    code: [Pool; 2],
    tables: [Pool; 2],
    /// Bytes of a lookup table, a power of two.
    table_len: u32,
    /// Bytes of the second table right behind each of EL0's, a power of two, or 0 if there is none.
    second_len: u32,
    /// For each level, memory for the next lookup table: where it is, and how many of its bytes are empty entries already.
    making: [Option<(u32, u32)>; 2],
    stops: Arc<Stops>,
    fresh: Arc<Fresh>,
    /// The units, and what changes about them.
    placed: Units,
    /// Of EL0 and EL1, known once there was a unit that needs one.
    gates: [Option<Gates>; 2],
    /// Of the pages that vCPUs have marks for, with [`Cache::marking`].
    runs: Option<Names>,
    /// Of the exits that are linked.
    links: Links,
    /// Of the sites that asked.
    sites: Sites,
    /// The pages with live units.
    pages: BTreeMap<Key, Page>,
    /// What others read of them.
    records: Arc<Pages>,
    /// What nobody finds any more, but somebody may have found. [`Cache::keep`] has it wait in `old`, in the order of their moments.
    replaced: Vec<Old>,
    old: Queue<(Moment, Old)>,
    /// The bytes of the entries in both.
    old_bytes: usize,
    /// Regions that are cut, until [`Cache::retire_regions`].
    cut_regions: Vec<Cut>,
    places: Places,
    /// Units that have gone, by [`Why`].
    gone: [u64; 6],
    /// As [`RoomLeft::back`].
    back: u64,
    /// For [`RoomLeft::soon`].
    watch: soon::Watch,
    slept: u64,
    taken_over: u64,
    /// The first of [`Tally::links`].
    linking: [u64; 4],
    /// As [`Tally::copies`].
    copies: [u64; 3],
    /// The keys of `pages`, for those awake and those asleep, of EL0 and EL1, in the order they came, woke or
    /// fell asleep.
    by_age: [[BTreeMap<u64, Key>; 2]; 2],
    /// How often a page has.
    ages: u64,
    /// Of each level, the pages that went and came back, and are to go before the others.
    trials: [Trial; 2],
    /// What is known of the pages that `make_room` or `met` dropped, until their frames change.
    made_room: Frames<Gone>,
    /// The frames in which programs write code themselves: see [`Cache::is_written`].
    written: Frames<()>,
    /// For each frame, the words that met an address with a tag and are to take tags out, in order.
    tagged: Frames<Vec<u16>>,
    /// The words of a frame that its units are to end in front of, in order: with true those of [`Cache::split_at`], that no unit goes past
    /// any more, and with false those where a region was placed, which older units may.
    splits: Frames<Vec<(u16, bool)>>,
    /// See [`Cache::break_at`].
    breaks: Breaks,
    /// The frames with units whose bytes may be others since then. The units are right only for whoever finds
    /// that they are not, and all of their pages are asleep until then.
    changed: Frames<Changed>,
    /// Where [`Cache::drop_lines`] is at work, once for each: units of there stay at their addresses, or it could pass some by.
    compared: Vec<u64>,
    /// Of each level, where the next search for a [stretch] begins.
    swept: [u32; 2],
    /// As [`Tally::largest_go`].
    largest_go: [u64; 2],
    /// As [`Tally::most_notes_at_once`].
    most_notes_at_once: usize,
    /// When what went for the last stretch gets free.
    last_stretch: Moment,
    /// Where the last access by hand for a tag was, at a place by its ARM physical address.
    met: Box<[u64]>,
    lookups: Vec<Lookup>,
    /// How often a table was asked for.
    asked: u64,
    /// In the order of their moments.
    retired: Queue<(Moment, Retired)>,
    /// How far the links of the page that waits there first have been looked at, if some have.
    straightened: Option<Straightened>,
    /// The bytes its units take in the code areas of EL0 and EL1.
    unfreed: [u32; 2],
    /// Units that have a slot.
    units: usize,
    /// The bytes of what is kept about pages and units, but for the [`Chunks`](chunks::Chunks) and `retired`, and how many of
    /// these are of units in `retired`.
    notes: usize,
    unfreed_notes: usize,
    /// Of the units', what each part takes, if that is counted: [`image::PARTS`].
    parts: [usize; image::PARTS.len()],
    /// What [`Inner::noted`] is to stay below.
    most_notes: usize,
    recent: Recent,
}

/// What is known of a page that went to make room.
struct Gone {
    digest: Option<PageDigest>,
    /// Its [`Page::used`], or 0 once it has come back.
    used: u64,
    /// Its [`Page::owed`], or 0 once it has come back.
    owed: u32,
}

struct Changed {
    /// Which of all such notes it is: someone may compare the frame, and the next drop make another.
    number: u64,
    /// The last time that was said.
    since: Moment,
    /// The drop has been through all of its pages, so the next one need not.
    all_asleep: bool,
}

/// Why units go.
#[derive(Clone, Copy)]
enum Why {
    Notes,
    Code,
    Changed,
    Tagged,
    Dropped,
    Split,
}

/// What a vCPU that was to go on did first. It hears nothing meanwhile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Took {
    /// It got code that nobody had at hand, from the translation file or the translator, and made room for it if there was none.
    Code,
    /// It made that room.
    Room,
}

/// What [`Cache::room`] says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RoomLeft {
    /// The percent of the room for the code of EL0 and EL1, and of that for notes, that nothing has let go of.
    pub code: [u64; 2],
    pub notes: u64,
    /// How many units ever went to make room for notes, and for code.
    pub gone: [u64; 2],
    /// How many were placed in a page that had lost as many so. Too few if more pages went than are remembered.
    pub back: u64,
    /// Of the units that went so, one of a thousand: how many of them came again within some 10 s. Those that nobody had used for longest, those that lay
    /// in the way of another, and those of which only a block lay there.
    pub soon: Soon,
}

/// What [`Cache::tally`] says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub units: u64,
    pub pages: u64,
    /// Of these, those that no address leads to at the moment.
    pub asleep: u64,
    /// Bytes that what is kept about units takes, and how many it may.
    pub notes: u64,
    pub most_notes: u64,
    /// Bytes of code for EL0 and EL1, and how many there may be.
    pub code: [u64; 2],
    pub most_code: [u64; 2],
    /// The same for lookup tables.
    pub tables: [u64; 2],
    pub most_tables: [u64; 2],
    /// How often a page was put to sleep, and how often one went to another address.
    pub slept: u64,
    pub taken_over: u64,
    /// How often a vCPU was let into a run of a program's own pages by walks, and how often a `TLBI` for one of them took
    /// that back.
    pub marked: u64,
    pub unmarked: u64,
    /// How often the vCPU of a `TLBI` for few pages had their run's mark: it lost it, as its tables don't lead there any more, or it kept it.
    pub looked: [u64; 2],
    /// How often a `TLBI` for few pages took the cache's lock, and how often there was no code at its addresses then: some page in the
    /// same 32 MiB was found by a larger mapping, or another page's count is at the same place.
    pub named: [u64; 2],
    /// How many pages slept instead of parting from their run, as a `TLBI` was for them, and how many `TLBI`s for some spaces were for so
    /// many addresses that no page was noted by them.
    pub aged: [u64; 2],
    /// How often a vCPU had to wait for the cache's lock, for that of a run and for that of a vCPU.
    pub waited: [u64; 3],
    /// How often a vCPU without the mark came to a page, and how many of the run's pages it looked at. In this order: it
    /// never had the run in this space; since a `TLBI` of all of the
    /// space; since one by address; since another page came to the run.
    pub asks: [(u64, u64); 4],
    /// How often a vCPU looked at once at all that a `TLBI` for a range had taken from it, how many runs it had again after
    /// that, how many not, as its tables led elsewhere, and how many it passed by, as nobody used them. And the cycles that all this took,
    /// where they are counted.
    pub given_back: [u64; 5],
    /// How often some pages left a run for one of their own, and how many.
    pub split: [u64; 2],
    /// How often an exit was linked, and how often not, so that its next jump comes here again: a unit was gone, the page that it
    /// leaves was asleep, there was no memory for a gate, somebody else had the lock.
    pub links: [u64; 5],
    /// Branches to an address in a register that asked where to go, those that remember one address or more, two or more, three or
    /// more and four, and those that gave up before.
    pub guesses: [u64; 6],
    /// How often somebody needed a page at another address, how many of it were awake then at others, and how
    /// many of these nobody used.
    pub copies: [u64; 3],
    /// How often a vCPU was to go on where no unit begins, after an interrupt or a fault mostly: in the middle of a unit, in one where
    /// it had come back to before, where none has the word in a row to enter, and in the middle of one that has it behind a later word.
    pub returns: [u64; 4],
    /// Units that went to make room for what is kept about others, or for the code of others.
    pub gone_for_notes: u64,
    pub gone_for_code: u64,
    /// Of the call of [`Cache::make_room`] for which the most code went, the bytes that were asked for in one piece, or 0 if the oldest pages
    /// went, and those that went.
    pub largest_go: [u64; 2],
    /// The bytes of notes that one call of [`Cache::make_room`] took at most.
    pub most_notes_at_once: usize,
    /// Those made from words that are others now, and those made again as an address turned out to have a tag.
    pub changed: u64,
    pub tagged: u64,
    /// Those of a frame that was dropped.
    pub dropped: u64,
    /// As [`RoomLeft::soon`]. Of all units if this counts.
    pub soon: Soon,
}

/// The keys of the pages that are awake, by their address.
#[derive(Default)]
struct Places {
    all: BTreeSet<(u64, u64, Ctx)>,
    /// Those that somebody has found by a larger mapping than a page, behind the address bits that it has. There are few, and few
    /// sizes.
    wide: BTreeSet<(u8, u64, u64, Ctx)>,
    /// How many [`Inner::pages`] there are, and of [`Inner::retired`] those with a page: those that are asleep as well.
    parts: Parts,
}

impl Places {
    fn list(&mut self, key: &Key, wide: Option<u8>) {
        self.all.insert((key.va_page, key.frame, key.ctx));
        if let Some(bits) = wide {
            self.wide.insert((bits, key.va_page, key.frame, key.ctx));
        }
    }

    fn unlist(&mut self, key: &Key, wide: Option<u8>) {
        self.all.remove(&(key.va_page, key.frame, key.ctx));
        if let Some(bits) = wide {
            self.wide.remove(&(bits, key.va_page, key.frame, key.ctx));
        }
    }

    /// The sizes of the larger mappings, in address bits, and with each the addresses of all those that have one of `va`.
    fn sizes(&self, va: &RangeInclusive<u64>) -> impl Iterator<Item = (u8, RangeInclusive<u64>)> {
        let mut from = Some(0);
        core::iter::from_fn(move || {
            let first = (from?, 0, 0, Ctx(0));
            let bits = self.wide.range(first..).next()?.0;
            from = bits.checked_add(1);
            Some((bits, around(va, bits)))
        })
    }

    /// These addresses, and those between them and all of the larger mappings that a page was found by.
    fn widened(&self, va: RangeInclusive<u64>) -> RangeInclusive<u64> {
        let found = |(bits, va): &(u8, RangeInclusive<u64>)| {
            self.of_size(*bits, va.clone()).next().is_some()
        };
        let sizes = self.sizes(&va).filter(found);
        sizes.fold(va.clone(), |all, (_, its)| {
            *all.start().min(its.start())..=*all.end().max(its.end())
        })
    }

    /// Notes by which mapping somebody has found a page, who is about to get a mark for it.
    fn found_by(&mut self, key: &Key, page: &mut Page, by: Mapping) {
        if by.bits > PAGE.ilog2() && page.wide.is_none_or(|bits| u32::from(bits) < by.bits) {
            let before = page.wide.replace(by.bits as u8);
            if !page.asleep {
                self.unlist(key, before);
                self.list(key, page.wide);
            }
        }
    }

    /// The pages that were found by a larger mapping than a page, if it has one of these addresses.
    fn within_wide(&self, va: &RangeInclusive<u64>) -> impl Iterator<Item = Key> {
        self.sizes(va).flat_map(|(bits, va)| self.of_size(bits, va))
    }

    /// Those at these addresses that were found by a mapping of `1 << bits` bytes.
    fn of_size(&self, bits: u8, va: RangeInclusive<u64>) -> impl Iterator<Item = Key> {
        let first = (bits, *va.start(), 0, Ctx(0));
        let last = (bits, *va.end(), u64::MAX, Ctx(u32::MAX));
        self.wide
            .range(first..=last)
            .map(|&(_, va_page, frame, ctx)| Key {
                frame,
                va_page,
                ctx,
            })
    }

    /// Every page that one of these addresses is in, or may be.
    fn at(&self, va: &RangeInclusive<u64>) -> impl Iterator<Item = Key> {
        let first = (va.start() & !(PAGE - 1), 0, Ctx(0));
        let last = (*va.end(), u64::MAX, Ctx(u32::MAX));
        let pages = (first <= last).then(|| self.all.range(first..=last));
        let pages = pages.into_iter().flatten();
        pages.map(|&(va_page, frame, ctx)| Key {
            frame,
            va_page,
            ctx,
        })
    }

    /// The page after `after` that begins at one of these addresses.
    fn next(&self, (first, last): (u64, u64), after: Option<Key>) -> Option<Key> {
        let first = (first, 0, Ctx(0));
        let from = after.map_or(Bound::Included(first), |key| {
            Bound::Excluded((key.va_page, key.frame, key.ctx))
        });
        if first.0 > last {
            return None;
        }
        let last = Bound::Included((last, u64::MAX, Ctx(u32::MAX)));
        let &(va_page, frame, ctx) = self.all.range((from, last)).next()?;
        Some(Key {
            frame,
            va_page,
            ctx,
        })
    }
}

/// No exit, or no slot.
const NONE: u32 = u32::MAX;

struct Page {
    /// That of its record, where all of this can be read without the lock that whoever goes there needs.
    code: Number,
    /// Every entry of its live units. There is at least one.
    starts: Starts,
    /// Its place in `by_age`.
    age: u64,
    /// Its age when it came, and when somebody was last seen to need it.
    came: u64,
    used: u64,
    /// Its address, or its space, was dropped, and nothing leads to its units. They are right for whoever
    /// finds the same frame there again, in a walk begun after every drop of it. Until then a TLBI
    /// passes it by, as it is not in `places`.
    asleep: bool,
    /// When it last fell asleep, with every cut written.
    slept: Moment,
    /// That of its run, whose mark a vCPU needs to come here. `None`: it is asleep, or any vCPU may.
    number: Option<u32>,
    /// The address bits of the largest mapping that anybody has found it by since it slept, if they are more than a page's.
    wide: Option<u8>,
    /// The slots of the regions that have words of it. None if it is asleep.
    regions: Vec<u32>,
    /// So many of its units went to make room, and haven't come back. Which ones nobody knows: the next that come are taken for them.
    owed: u32,
}

impl Page {
    /// Those of its record and of its run.
    const fn numbers(&self) -> (Number, Option<u32>) {
        (self.code, self.number)
    }
}

/// What changes about a unit, and what is asked for when it does.
struct State {
    /// Its page, for as long as it is there.
    page: Number,
    /// How many exits it has.
    exits: u16,
    /// How many [sites](guesses), whose stubs are behind those of the exits.
    sites: u16,
    /// The first of the [links](Link) to its gates, and of those that go past them, or [`NONE`]. A dropped unit has none: the first of these
    /// is then the next unit that was dropped with it, or [`NONE`].
    lists: [u32; 2],
    /// Its last block of gates, or [`NONE`].
    gates: u32,
    /// The word of the entry that the gate is for. There may be others with the same code.
    first: u16,
    front: Front,
    stands: Stands,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stands {
    /// It was dropped, and stays until no vCPU can be in it.
    No,
    /// It can be found.
    Yes,
    /// And there may be a region that is entered where it is.
    WithRegion,
}

impl State {
    /// What a slot without a unit is said to have.
    const GONE: State = State::of(Number(NONE), [0; 2], Stands::No);

    const fn of(page: Number, [exits, sites]: [u16; 2], stands: Stands) -> State {
        State {
            page,
            exits,
            sites,
            lists: [NONE; 2],
            gates: NONE,
            first: 0,
            front: Front::None,
            stands,
        }
    }

    /// Whether whoever comes to this word from elsewhere goes by the gate in front of the unit.
    fn is_way_to(&self, word: u32) -> bool {
        self.front == Front::Way && u32::from(self.first) == word
    }

    /// Whether it can still be found.
    fn is_live(&self) -> bool {
        self.stands != Stands::No
    }

    fn has_region(&self) -> bool {
        self.stands == Stands::WithRegion
    }

    /// Of a live unit.
    fn set_region(&mut self, has_region: bool) {
        assert!(self.is_live(), "a region of a unit that was dropped");
        self.stands = if has_region {
            Stands::WithRegion
        } else {
            Stands::Yes
        };
    }

    /// The first of each list of links to it.
    fn links(&self) -> [u32; 2] {
        if self.is_live() {
            self.lists
        } else {
            [NONE; 2]
        }
    }

    /// It can't be found any more, nor does a link lead to it. `next`: the unit that was dropped before it, or [`NONE`].
    fn go(&mut self, next: u32) {
        assert!(self.is_live(), "a unit was dropped twice");
        assert!(self.lists == [NONE; 2], "a dropped unit has links");
        (self.stands, self.lists) = (Stands::No, [next, NONE]);
    }

    /// The unit that was dropped before this one.
    fn next(&self) -> u32 {
        if self.is_live() { NONE } else { self.lists[0] }
    }

    /// The bytes of the stubs of its exits, and of its sites.
    fn stubs(&self) -> [u32; 2] {
        [self.exits, self.sites].map(|count| u32::from(count) * EXIT_LEN)
    }
}

/// The gate in front of a unit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Front {
    /// There is none yet.
    None,
    /// Whoever comes from elsewhere goes by it.
    Way,
    /// It is of the run that the page was in before. Somebody may still be there.
    Old,
}

/// A place for two gates of a unit, of those that aren't in front of its code. Behind them is how many it has, and the unit's block
/// before it. The bytes in a gate that say which mark it asks for are aligned, as they are [written](Inner::renumber) while it is used.
struct Block;

impl Block {
    const LEN: u32 = GRAIN;
    const GATES: u32 = 2;
    const HEAD: u32 = Block::LEN - 4;

    /// Offsets are multiples of the length, and so is what stands for [`NONE`].
    const fn head(before: u32, gates: u32) -> u32 {
        before & !(Block::LEN - 1) | gates
    }

    /// The block before this one, and how many gates it has.
    fn read(area: &Area, block: u32) -> (u32, u32) {
        let head = area.load(block + Block::HEAD);
        let before = head & !(Block::LEN - 1);
        let none = before == Block::head(NONE, 0);
        (if none { NONE } else { before }, head & (Block::LEN - 1))
    }

    const fn gate(block: u32, n: u32) -> u32 {
        block + 2 + n * GATE_LEN
    }
}

const _: () = assert!(Block::gate(0, Block::GATES) <= Block::HEAD);

/// How far into a gate the host address is, if it is in one, for an address in the code's area that no unit has. `byte` reads the
/// area. From [`GATE_SHUT`] on, the gate was shut.
#[must_use]
pub fn in_gate(host: u64, byte: impl Fn(u64) -> u8) -> Option<u32> {
    let has = |at: u64, all: &[u8]| (at..).zip(all).all(|(at, its)| byte(at) == *its);
    // Both kinds have the same two instructions there, but one of them has them far from its start.
    let is_shut = |at: u64| has(at, &SHUT_OPCODE) && has(at + u64::from(SHUT_JMP), &[JMP]);
    if is_shut(host) {
        return Some(GATE_SHUT);
    }
    if byte(host) == JMP && is_shut(host - u64::from(SHUT_JMP)) {
        return Some(GATE_SHUT + SHUT_JMP);
    }
    let grain = host & !(u64::from(GRAIN) - 1);
    if region_gates().any(|at| {
        let gate = grain + u64::from(at);
        let begins: &[u8] = if at == REGION_FRONT - FRONT_GATE_LEN {
            &GATE_OPCODE
        } else {
            &REGION_OPCODE
        };
        gate <= host && has(gate, begins)
    }) {
        // A region's has no part of its own that is shut.
        return Some(0);
    }
    let in_blocks = (0..Block::GATES).map(|n| Block::gate(0, n));
    let mut gates = in_blocks
        .chain([FRONT - FRONT_GATE_LEN])
        .map(|at| grain + u64::from(at));
    let gate = gates.find(|&gate| {
        (gate..gate + u64::from(GATE_SHUT)).contains(&host) && has(gate, &GATE_OPCODE)
    })?;
    Some((host - gate) as u32)
}

/// Dropped, with memory that a vCPU may still be using.
enum Retired {
    /// Of one key, and the slot of the first. [`NONE`], if its page only fell asleep, or lost its marks. And [`Page::wide`].
    Units(Key, u32, Option<u8>),
    /// Nothing: from then on the links between a page and others of its run may go without gates.
    Came(Key),
    /// The same for those from a page that left its run to others that did so with it.
    Parted(Key),
    /// Of a run that went.
    Number(u32),
    Table {
        level: usize,
        at: u32,
        len: u32,
    },
}

/// What a vCPU without the lock may still be reading.
enum Old {
    /// The entries that a page had.
    Starts(Starts),
    /// The number of a page that is gone.
    Page(Number),
}

/// The bytes that a page takes besides its units' and its entries': in four trees, whose nodes may be half empty.
const PAGE_NOTES: usize = 512;

/// A page with so many entries gets no unit more before all of its units have gone. A program can have several units for each of a page's words,
/// each entered at every loop in it, and nobody can refuse the memory that the list of them takes: here some 200 KiB, and three times that
/// for a moment while it grows. It is four for each word of a page of 16 KiB.
const MOST_STARTS: usize = 1 << 14;

/// The same for what is known of a page that has gone, or of one with tags: in one tree.
const GONE_NOTES: usize = 128;

/// The share of the code area, or of the bytes for notes, that is made free at once: one of two to this power. Whoever needs
/// it waits for that, and every vCPU is asked to let go, so it is neither to be much nor often.
const BITE: u32 = 6;
/// The same for somebody to whom smaller ones were of no use.
const LARGEST_BITE: u32 = 3;
/// So many pages go at least each time that somebody makes room, though its vCPU is called meanwhile: some 0.1 ms, for more than a unit takes.
const PAGES_AT_LEAST: usize = 16;
/// The same once it has taken over [`LONG`] cycles, some 0.1 ms. For each step it may wait for one of every other vCPU, if all want room.
const STEPS_ENOUGH: usize = 4;
const LONG: u64 = 300_000;

/// What a vCPU has done of some work that it may leave in the middle.
struct Steps {
    since: u64,
    done: usize,
}

impl Steps {
    fn begin() -> Steps {
        let since = locks::clock();
        Steps { since, done: 0 }
    }

    /// Whether it may leave the rest for later. Not by time where the model of the vCPUs has each run come out the same again.
    fn are_enough(&self) -> bool {
        let is_long =
            || !cfg!(feature = "orders") && locks::clock().saturating_sub(self.since) > LONG;
        self.done >= PAGES_AT_LEAST || self.done >= STEPS_ENOUGH && is_long()
    }
}

/// So many times room in one piece is made for the same unit, as others may have taken from it, before the oldest pages go.
const STRETCHES: u32 = 8;

/// The share that is the last to fill. While it does, pages are put to sleep, until as large a share of them sleeps.
const LAST: usize = 8;

/// How many pages are put to sleep at most as a new one comes, and at how many somebody looks for each. It costs what the links to
/// all their units do, and if all are used all the time, it is for nothing.
const TIRED: usize = 4;
const LOOKS: usize = 8;

/// How many digests of dropped pages are kept at most, in some 3 MiB, and how many frames' words that met tags.
/// Past that one is forgotten for each that comes: all at once would take the cache's lock for milliseconds. Neither takes more than a 16th
/// of the bytes for notes.
const REMEMBERED: usize = 1 << 16;

/// The places in [`Inner::met`]. Two words at one place that take turns are met for ever, so there are more
/// than a program has at work at once.
const MET: usize = 1 << 10;

/// Whoever comes to a page at another address looks at so many copies of it that sleep for one to take over, and puts so many of those that
/// nobody uses to sleep. Copies in use are not counted: a page of a library that 40 programs had for themselves was made anew for each that
/// came, as one that had ended was never seen behind the first 32. To look at one in use takes some 50 ns.
const LOOKED_AT: usize = 32;

/// About so many ARM addresses are in the code of one of macOS's units: 8.6.
const PCS: usize = 9;

/// So many links of a page that is about to sleep, to go or to leave its run are cut before others may have the cache's lock: some 20 us.
/// The order model has small pages.
const LINKS_AT_ONCE: usize = if cfg!(feature = "orders") { 1 } else { 32 };

/// What one [`Cache::reclaim`] goes through at most of each kind: links to look at, units, and all else that waits.
///
/// On a Zen 4 a link takes 0.09 us, a page that only slept 0.2, an old list or number up to 0.5 and a unit up to 1. So this is some 100 us
/// at most. A page can have thousands of links, and of units: it is no unit of work.
const AT_ONCE: usize = 64;
/// So many pages a vCPU without work drops or frees before it looks for work again: some 50 microseconds.
const PAGES_AHEAD: usize = 4;

/// How much more may be gone through in one piece.
struct Frees {
    /// Of what vCPUs without the lock may have been reading.
    old: usize,
    /// Of the rest, each link and unit by itself.
    others: usize,
    /// One of the two was too little.
    is_over: bool,
}

impl Frees {
    fn new() -> Frees {
        Frees {
            old: orders::few(AT_ONCE),
            others: orders::few(AT_ONCE),
            is_over: false,
        }
    }
}

/// What came of it.
#[derive(PartialEq, Eq)]
enum Freed {
    /// The units of a page, or a table.
    Some,
    /// Neither, but there is more to go through.
    Little,
    Nothing,
}

/// How many units `drop_changed` compares at one taking of the lock.
const COMPARED_AT_ONCE: usize = 64;
/// So many places of [links](Links) are looked at for others to move, each time that somebody has the lock and frees something: some
/// microseconds at most.
const GATHERED: usize = 16;
/// So many slots of units that changed are gathered, to cut off those of a page together.
const CHANGED_AT_ONCE: usize = 1 << 12;

fn level(ctx: Ctx) -> usize {
    usize::from(ctx.has(Ctx::EL1))
}

impl Cache {
    /// As [`Cache::new_for`], for threads that have a CPU each.
    #[cfg(not(target_os = "none"))]
    #[must_use]
    pub fn new(user: Level, kernel: Level, cpus: usize, entries: u32) -> Cache {
        Cache::new_for(user, kernel, cpus, entries, Waits::SPINNING)
    }

    /// A cache for vCPUs 0 to `cpus` less one, each of them away, with lookup tables of
    /// `entries`, rounded up to a power of two. They wait for each other by `waits`.
    #[must_use]
    pub fn new_for(user: Level, kernel: Level, cpus: usize, entries: u32, waits: Waits) -> Cache {
        let table_len = entries.clamp(4, 1 << 24).next_power_of_two() * size_of::<Entry>() as u32;
        let placed = Units::new([&user.code, &kernel.code]);
        let places = Places::default();
        let (tagged, changed, made_room) = (Frames::new(), Frames::new(), Frames::new());
        // Few frames are in any of the four. Of those that made room a full cache knows thousands, so whoever makes a unit would take the
        // lock for most of what is beside them.
        let (splits, written) = (changed.beside(), tagged.beside());
        let records = Arc::new(Pages::new(user.code.len() + kernel.code.len(), waits));
        let codes = [user.code.entries(), kernel.code.entries()];
        let code = [user.code, kernel.code].map(|area| Pool::new(area, waits));
        let stops = Arc::new(Stops::new(waits));
        let fresh = Arc::new(Fresh::new(cpus));
        let entries_of = [user.tables.entries(), kernel.tables.entries()];
        Cache {
            moments: Moments::new(cpus),
            entries: entries_of,
            codes,
            spaces: [code[0].space.clone(), code[1].space.clone()],
            stops: stops.clone(),
            fresh: fresh.clone(),
            records: records.clone(),
            left: placed.left(),
            tables_dropped: Line(AtomicU64::new(0)),
            busy: AtomicU64::new(0),
            put_off: PutOff::new(),
            is_short: AtomicBool::new(false),
            longest: [const { Longest::new() }; 2],
            has_helper: AtomicBool::new(false),
            not_tagged: tagged.absent(),
            not_split: splits.absent(),
            none_made_room: made_room.absent(),
            not_written: written.absent(),
            not_changed: changed.absent(),
            returns: [const { AtomicU64::new(0) }; 4],
            runs: None,
            parts: places.parts.clone(),
            inner: Box::new(Lock::new(
                Inner {
                    code,
                    tables: [user.tables, kernel.tables].map(|area| Pool::new(area, waits)),
                    table_len,
                    second_len: 0,
                    making: [None; 2],
                    stops,
                    fresh,
                    placed,
                    gates: [None; 2],
                    links: Links::new(),
                    sites: Sites::new(),
                    pages: BTreeMap::new(),
                    places,
                    records,
                    replaced: Vec::new(),
                    old: Queue::new(),
                    old_bytes: 0,
                    cut_regions: Vec::new(),
                    gone: [0; 6],
                    back: 0,
                    watch: soon::Watch::new(),
                    slept: 0,
                    taken_over: 0,
                    linking: [0; 4],
                    copies: [0; 3],
                    by_age: Default::default(),
                    ages: 1,
                    trials: Default::default(),
                    made_room,
                    written,
                    runs: None,
                    tagged,
                    splits,
                    breaks: alloc::vec![[None; BREAKPOINTS]; cpus].into(),
                    swept: [0; 2],
                    largest_go: [0; 2],
                    most_notes_at_once: 0,
                    last_stretch: Moment::PAST,
                    changed,
                    compared: Vec::new(),
                    met: alloc::vec![0; MET].into(),
                    lookups: Vec::new(),
                    asked: 0,
                    retired: Queue::new(),
                    straightened: None,
                    unfreed: [0; 2],
                    units: 0,
                    notes: 0,
                    unfreed_notes: 0,
                    parts: [0; image::PARTS.len()],
                    most_notes: usize::MAX,
                    recent: Recent::new(),
                },
                waits,
            )),
        }
    }

    /// The same cache with a second table of `entries`, a power of two, right behind each lookup table of EL0's, for hosts whose code
    /// looks there ([`second_offset`]) before it leaves for an address that the first table doesn't have. It has what the first one
    /// got, and units that nobody has gone to yet, as long as no other wants the place. So a first visit needs no way out.
    /// No table has been asked for yet.
    #[must_use]
    pub fn backed(self, entries: u32) -> Cache {
        assert!(entries.is_power_of_two() && entries <= 1 << 24, "{entries}");
        self.inner.lock().second_len = entries * size_of::<Entry>() as u32;
        self
    }

    /// The same cache, but what it keeps about units takes no more than about `bytes` from the allocator: past
    /// that, pages make room. Some 170 KiB that it has before the first unit, whatever its size, come on top.
    #[must_use]
    pub fn taking(self, bytes: usize) -> Cache {
        self.inner.lock().most_notes = bytes;
        self
    }

    /// The same cache, where each vCPU has to find a program's own code by a walk of its own before it runs that, and
    /// again after each `TLBI` for it, but keeps the links that lead there. Their marks are at [`Gates::marks`] from
    /// the state register of each vCPU, and here is one set for each. All of them are 0.
    ///
    /// Without marks there is one space for all: whoever goes to an address finds what any other has found there.
    #[must_use]
    pub fn marking(self, sets: Box<[&'static MarkSet]>) -> Cache {
        self.with(Marks::new(sets))
    }

    fn with(mut self, marks: Marks) -> Cache {
        let names = Names::new(marks, self.inner.waits());
        self.runs = Some(names.runs.clone());
        self.inner.lock().runs = Some(names);
        self
    }

    /// One turn of a loop that waits for other vCPUs, for [`Cache::passed`] say.
    pub fn pause(&self) {
        (self.inner.waits().pause)(0);
    }

    /// The moment to give [`Cache::place`]. Take it before the walk and the copy of the page.
    #[must_use]
    pub fn now(&self) -> Moment {
        self.moments.now()
    }

    /// The code of a page's word, counted from the page's first, for vCPU `cpu`, which may enter the page from then on.
    /// `key` comes from a walk of its own, and from its frame's bytes as they were at `since` or later.
    ///
    /// `look` says of some pages whether the vCPU's tables lead to them now: of this one, and of others that go together
    /// with it. It is asked only where pages have [marks](Cache::marking), and mostly while no lock is held, but not always:
    /// it asks nothing of the cache.
    #[must_use]
    pub fn find(
        &self,
        cpu: usize,
        key: &Key,
        word: u32,
        since: Moment,
        look: impl FnMut(&mut [Asked]),
    ) -> Option<Found> {
        self.find_by(cpu, key, word, since, &mut Looks(look))
    }

    /// The same for a vCPU that can say of a whole table whether it is as it was. Then it need not look at each page that it
    /// had before.
    #[must_use]
    pub fn find_by(
        &self,
        cpu: usize,
        key: &Key,
        word: u32,
        since: Moment,
        walks: &mut dyn Walks,
    ) -> Option<Found> {
        self.find_among((cpu, key, since), walks, |_, entries| {
            self.entry(key, entries, word)
        })
    }

    /// The same for a vCPU that comes back from elsewhere, and may do so in the middle of a unit: [`Cache::row_near`].
    #[must_use]
    pub fn find_back(
        &self,
        cpu: usize,
        key: &Key,
        word: u32,
        since: Moment,
        walks: &mut dyn Walks,
    ) -> Option<WayBack> {
        self.find_among((cpu, key, since), walks, |(number, life), entries| {
            Some(match self.entry(key, entries, word) {
                Some(entry) => WayBack::Entry(entry),
                None => WayBack::Near(Near {
                    number,
                    life,
                    entries: self.entries_before(key, entries, word),
                }),
            })
        })
    }

    /// The row in which a vCPU may go on with a word of its page behind one of these entries, with the registers and flags where that
    /// has them. No code may lead there. It takes no lock.
    ///
    /// # Safety
    ///
    /// This vCPU got `near` for that word from [`Cache::find_back`], and has not been [`Cache::quiet`] or away since.
    #[must_use]
    pub unsafe fn row_near(&self, near: &Near, word: u32) -> Option<(Middle, Origin)> {
        let &Near {
            number,
            life,
            entries,
        } = near;
        let place = |entry: &Found, row: Origin| {
            let place = Middle {
                number,
                life,
                unit: entry.unit,
                word: row.row.word - ((row.pc - entry.pc) / 4) as u32,
                start: row.start,
            };
            (place, row)
        };
        let near = || entries.iter().flatten();
        let found = near().find_map(|entry| {
            // SAFETY: whoever frees the unit waits for this vCPU.
            let row = unsafe { self.left.way_in(entry.host, word) }?;
            Some(place(entry, row))
        });
        // Then it is worth a look at each row of these units: it takes less than to make one that begins here, and a loop that is entered
        // in its middle is worse code for as long as the vCPU stays in it.
        let among_all = || {
            let is_first = |&(at, entry): &(usize, &Found)| {
                near().take(at).all(|other| other.unit != entry.unit)
            };
            near().enumerate().filter(is_first).find_map(|(_, entry)| {
                // SAFETY: as before.
                let row = unsafe { self.left.way_in_any(entry.host, word) }?;
                Some(place(entry, row))
            })
        };
        let (found, how) = match found {
            None => among_all().map_or((None, 2), |row| (Some(row), 3)),
            found => (found, 0),
        };
        self.returns[how].fetch_add(1, Ordering::Relaxed);
        found
    }

    /// A row that this vCPU has just left, as [`Cache::row_near`] would find it. `None`: nobody may go on there, or its unit is
    /// gone. It takes no lock.
    ///
    /// # Safety
    ///
    /// This vCPU is not away.
    #[must_use]
    pub unsafe fn left_at(&self, origin: &Origin) -> Option<Middle> {
        if !origin.row.enter {
            return None;
        }
        let (number, life) = self.records.at_place(&origin.key)?;
        let code = self.records.code(number)?;
        let (_, word) = self.entries((code, life), |entries| {
            let near = entries.before(origin.row.word).into_iter().flatten();
            // Others may have begun in between.
            let mut all = near.chain(entries.all());
            let its = all.find(|start| start.slot == origin.unit.slot);
            its.map(Start::word)
        })?;
        Some(Middle {
            number,
            life,
            unit: origin.unit,
            word: word?,
            start: origin.start,
        })
    }

    /// Whether vCPU `cpu` may go to such a row without a walk, as [`Cache::follow`] says of an entry. For that the page must still
    /// be for the same frame, address and context, and enter that very unit at that word, and this vCPU have its mark now. It
    /// takes no lock, and does not look at the row.
    ///
    /// # Safety
    ///
    /// This vCPU is not away, and the answer is of no use to it after its next [`Cache::quiet`].
    #[must_use]
    pub unsafe fn again(&self, cpu: usize, place: &Middle) -> bool {
        let &Middle {
            number,
            life,
            unit,
            word,
            start: _,
        } = place;
        let stands = self.records.code(number).and_then(|code| {
            self.entries((code, life), |entries| {
                entries.of(word).any(|start| start.slot == unit.slot)
                    && self.left.generation(unit.slot) == unit.generation
            })
        });
        let may = matches!(stands, Some((run, true)) if self.may(cpu)(run));
        if may {
            self.returns[1].fetch_add(1, Ordering::Relaxed);
        }
        may
    }

    fn counted<'a>(&'a self, cpu: usize, walks: &'a mut dyn Walks) -> Counted<'a> {
        let wider = self.runs.as_ref().map(|runs| &runs.wider);
        Counted::new((&self.parts, wider), cpu, walks)
    }

    fn find_among<T>(
        &self,
        (cpu, key, since): (usize, &Key, Moment),
        walks: &mut dyn Walks,
        its: impl Fn((Number, u32), pages::Entries<'_>) -> Option<T>,
    ) -> Option<T> {
        /// So many turns of its own a vCPU takes at most. Then it does it all with the lock, or two might go on for ever.
        const TURNS: usize = 16;
        /// So many steps a vCPU does at least for pages that leave a run, though it is [called](Walks::is_called) meanwhile: it begins with a
        /// look at all of the run, which was for nothing otherwise. A step takes some 6 us, and 0.1 to 3 ms while all others want the
        /// cache's lock.
        const STEPS_AT_LEAST: usize = 4;
        let mut walks = self.counted(cpu, walks);
        let mut tried = Vec::new();
        let mut turns = 0;
        let look = |(number, life): (Number, u32), code: &Code| {
            self.entries((code, life), |entries| its((number, life), entries))
        };
        let mut inner = loop {
            let mut said = None;
            // Nearly always there is a page, and this is asked very often.
            if let Some((number, life)) = self.records.at_place(key)
                && let Some(code) = self.records.code(number)
                && let Some((run, found)) = look((number, life), code)
            {
                let found = found?;
                if self.may(cpu)(run) {
                    return Some(found);
                }
                code.is_used();
                if let (Some(runs), Some(asked)) = (&self.runs, run) {
                    match runs.ask(cpu, asked, Some(key), &mut walks) {
                        // The mark is for the pages that the run has now. What was found before may have been cut since, and its jumps
                        // stay as they were then: one may go straight to a page that has left the run, which this vCPU has not found.
                        // What is there now goes only to where whoever has the mark may go, and stands until this vCPU is quiet.
                        //
                        // If it still has the mark behind that look, it had it all the time, as nobody else gives it one. Otherwise the page may
                        // have left the run and come back meanwhile, for a vCPU whose tables still lead there, and nobody has asked this one's.
                        Asking::In => {
                            if let Some((now, found)) = look((number, life), code)
                                && now == run
                                && self.may(cpu)(run)
                            {
                                return found;
                            }
                        }
                        Asking::Astray => return None,
                        other => said = Some((asked, other)),
                    }
                }
            }
            // A page of the file mostly is the first of its frame, and then there is nothing to take over either.
            if turns == 0 && !self.records.has_frame(key.frame) {
                return None;
            }
            let mut inner = self.inner.lock();
            if turns == 0 && !inner.pages.contains_key(key) {
                inner.take_over(key, &self.moments);
                // To write all of a page's addresses anew takes some microseconds, and to put one to sleep does.
                inner = inner.give_way();
                // For the next that need it at other addresses, as nobody can take over one that is awake. So there are few more
                // copies than programs that run.
                for unused in inner.unused(key, &self.moments) {
                    // One that all programs call may have thousands of links, and to cut all takes milliseconds.
                    let mut is_called = false;
                    while !is_called && inner.thin(&unused, LINKS_AT_ONCE, false) {
                        (inner, is_called) = inner.give_way_and(|| walks.is_called());
                    }
                    if !is_called && inner.is_unused(&unused, &self.moments) {
                        self.put_to_sleep(&mut inner, unused);
                        (inner, is_called) = inner.give_way_and(|| walks.is_called());
                    }
                    // The next that comes for the frame goes on.
                    if is_called {
                        break;
                    }
                }
            }
            let Some(runs) = self.runs.as_ref().filter(|_| turns < TURNS) else {
                break inner;
            };
            turns += 1;
            let who = (cpu, key, since);
            match self.turn(&mut inner, runs, who, said, &tried, &mut walks) {
                Turn::Again => {}
                Turn::Never => return None,
                Turn::Part(parting) => {
                    let mut left = Some(parting);
                    let mut steps = 0;
                    while let Some(mut parting) = left {
                        steps += 1;
                        // As above. What goes to a gate now, or asks again, has to in any case as the page leaves.
                        let next = parting.next(runs);
                        let stays = !parting.sleeps();
                        let has_more =
                            next.is_some_and(|key| inner.thin(&key, LINKS_AT_ONCE, stays));
                        left = if has_more {
                            Some(parting)
                        } else {
                            self.part_on(&mut inner, parting, &mut walks)
                        };
                        let is_called;
                        (inner, is_called) = inner.give_way_and(|| walks.is_called());
                        if is_called
                            && steps >= STEPS_AT_LEAST
                            && let Some(parting) = left.take()
                        {
                            self.part_later(&mut inner, parting);
                            return None;
                        }
                    }
                }
                Turn::Look(numbers) => {
                    drop(inner);
                    self.ask_for_one(runs, cpu, numbers, &mut tried, &mut walks);
                }
            }
        };
        if !self.let_in(&mut inner, cpu, key, since, &mut walks) {
            return None;
        }
        let page = inner.pages.get(key)?;
        let life = self.records.code(page.code)?.life();
        its((page.code, life), page.starts.entries())
    }

    /// Compares what was made from a frame, if its bytes were said to change, with `words`, a copy taken
    /// after `since`: drops the units that were made from others, and [`Cache::find`] finds those that
    /// are left. A kernel says so of each page of code it brings in, and most have the bytes they had. False if
    /// nobody said so, or somebody else has compared them, and there is nothing new to find.
    pub fn compare(&self, frame: u64, since: Moment, words: &[u32]) -> bool {
        // Nearly always.
        if self.not_changed.has(frame) {
            return false;
        }
        let mut inner = self.inner.lock();
        if inner
            .changed
            .get(&frame)
            .is_none_or(|changed| since < changed.since)
        {
            return false;
        }
        inner.changed.remove(frame);
        let mut last = Bound::Included(first_of(frame));
        while let Some((&key, page)) = inner.pages.range((last, Bound::Unbounded)).next()
            && key.frame == frame
        {
            last = Bound::Excluded(key);
            let mut slots = slots_of(&page.starts);
            slots.retain(|&slot| {
                let unit = inner.placed.of(slot);
                let is_same = unit.notes().source.is_of(words);
                if is_same {
                    unit.is_right(since);
                }
                !is_same
            });
            if !slots.is_empty() {
                inner.tagged.remove(frame);
                inner.splits.remove(frame);
                self.cut(&mut inner, key, Some(&slots), Why::Changed);
            }
        }
        true
    }

    /// Copies a unit into memory. It is made from the words that the page had after `since`, and `digest` is theirs, if
    /// anybody will ask for it. Returns the unit and the address of its first byte, which is where a vCPU that has found
    /// nothing may go.
    ///
    /// If the page has more entries than any but a program made for that, all of its other units go.
    pub fn place(
        &self,
        key: Key,
        since: Moment,
        digest: Option<PageDigest>,
        image: &Image,
        addresses: &dyn Addresses,
    ) -> Result<(UnitId, u64), PlaceError> {
        if image.pages() > 1 {
            return Err(PlaceError::Alone);
        }
        let has_gates = self.runs.is_some();
        let ready = Ready::new(image, has_gates).ok_or(PlaceError::Full(0))?;
        let len = ready.len;
        let level = level(key.ctx);
        // Units of a frame that nobody has compared since are asleep, all of them.
        let is_overtaken = |inner: &Inner| {
            inner.changed.contains_key(&key.frame) || inner.recent.overtook(&key, since)
        };
        let mut frees = Frees::new();
        let (written, mut inner) = loop {
            // Without the lock, as most of the time goes into this.
            if let Some(room) = self.spaces[level].take(ready.len, Some(&key)) {
                let written = self.write(&key, &ready, room, addresses);
                break (written.ok_or(PlaceError::OutOfReach)?, self.inner.lock());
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
        // Looked up once, as this has the lock. Nothing below takes this page away.
        let page = inner.pages.get(&key);
        let is_crowded = page.is_some_and(|page| page.starts.len() >= MOST_STARTS);
        let mut page = page.map(Page::numbers);
        if is_crowded {
            self.cut(&mut inner, key, None, Why::Notes);
            page = inner.pages.get(&key).map(Page::numbers);
        }
        // Before it is there, as it may be the only one awake.
        if page.is_none() {
            self.tire(&mut inner, level);
            self.drop_ahead(&mut inner, level, BITE, 2);
        }
        // One alone may take more than there is for all.
        let is_much = |inner: &Inner| {
            inner.units > 0 && inner.noted() + ready.kept + PAGE_NOTES > inner.most_notes
        };
        while is_much(&inner) || !inner.has_number(page) {
            self.free_more(&mut inner, &mut frees, 0)?;
        }
        let mut starts = Vec::new();
        let placed = inner.place((key, page), ready, written, &mut starts);
        inner.lead_to(&key, starts, 1);
        self.keep(&mut inner);
        let (placed, at, number) = placed.ok_or(PlaceError::OutOfReach)?;
        inner.placed.of(placed.slot).is_right(since);
        if inner.runs.is_none() {
            inner.wake(&key);
        }
        if digest.is_some()
            && let Some(code) = self.records.code(number)
        {
            code.set_digest(digest);
        }
        inner.code[level].space.let_go(Some((&key, len)));
        Ok((placed, inner.code[level].area.run(at)))
    }

    /// Writes a unit into a room, ready to run. `None` if something it needs is out of reach. A hot path, so
    /// without the lock.
    fn write<'a>(
        &self,
        key: &Key,
        ready: &Ready<'_>,
        mut room: Room<'a>,
        addresses: &dyn Addresses,
    ) -> Option<Written<'a>> {
        let view = &ready.view;
        let (mut gates, mut front) = (None, None);
        if self.runs.is_some() {
            // Every displacement in the unit lies between these two.
            let ends = [room.run(0), room.run(ready.len).wrapping_sub(4)];
            let its = addresses.gates(key.ctx)?;
            for at in ends {
                displacement(at, its.walk)?;
            }
            gates = Some(its);
            // Nearly all units are entered from elsewhere, and here the memory is at hand. If the page comes to another run
            // meanwhile the first who comes writes it again.
            let page = self.records.at_place(key);
            let run = page.and_then(|(number, _)| Some(self.records.code(number)?.run()));
            if let Some(number) = run.filter(|&run| run < Code::OPEN)
                && let Some(entry) = view.entries().find(|entry| entry.host == 0)
            {
                let shut = ready.len - SHUT_LEN;
                let (flag, pc) = (its.marks + number, key.pc(entry.word));
                let ways = (room.run(FRONT), room.run(shut));
                let (gate, end) = front_gate(ways.0, flag, pc, ways.1, its.walk);
                room.copy(FRONT - FRONT_GATE_LEN, &gate);
                room.copy(shut, &end);
                front = Some((number, entry.word as u16));
            }
        }
        let room = self.fill(key, ready, room.behind(FRONT), addresses)?;
        Some(Written { room, gates, front })
    }

    /// Writes a unit's code and the stubs of its exits to the start of a room that has as much.
    fn fill<'a>(
        &self,
        key: &Key,
        ready: &Ready<'_>,
        mut room: Room<'a>,
        addresses: &dyn Addresses,
    ) -> Option<Room<'a>> {
        let view = &ready.view;
        let link = addresses.stub(Stub::Link, key.ctx)?;
        let stubs = (view.exits().len() + view.sites().count()) as u32;
        let last = view.code.len() as u32 + stubs * EXIT_LEN;
        let ends = [room.run(0), room.run(last).wrapping_sub(4)];
        for at in ends {
            displacement(at, link)?;
        }
        room.copy(0, view.code);
        relocate(&mut room, view.relocs().flatten(), key, addresses)?;
        for (displacement, stub, word) in ready.exits() {
            write_exit(&mut room, displacement, stub, word, link);
        }
        let mut sites = ready.sites().peekable();
        if sites.peek().is_some() {
            let site = addresses.stub(Stub::Site, key.ctx)?;
            for at in ends {
                displacement(at, site)?;
            }
            for (at, stub, lookup) in sites {
                write_exit(&mut room, at, stub, lookup, site);
            }
        }
        Some(room)
    }

    /// Whether there are no units of a page yet: neither awake nor asleep.
    #[must_use]
    pub fn is_new(&self, key: &Key) -> bool {
        self.records.at_place(key).is_none()
    }

    /// Puts more units in place of a page that has some. Nobody has asked for these, so nothing goes to make room for them.
    /// One is left out if there is another at each of its entries. False: the page is to get no more, as it changed or
    /// went after `since`, or as there is little room.
    pub fn place_more(
        &self,
        key: Key,
        since: Moment,
        images: &[Image],
        addresses: &dyn Addresses,
    ) -> bool {
        let level = level(key.ctx);
        let mut has_room = true;
        let mut all = Vec::with_capacity(images.len());
        let space = &self.spaces[level];
        let has_gates = self.runs.is_some();
        let ready = |image| Ready::new(image, has_gates);
        for ready in images.iter().filter_map(ready) {
            // So that nothing has to go for them soon either.
            let has_spare = space.free() > u64::from(self.codes[level].len()) / 4;
            let Some(room) = has_spare.then(|| space.take(ready.len, None)).flatten() else {
                has_room = false;
                break;
            };
            if let Some(written) = self.write(&key, &ready, room, addresses) {
                all.push((ready, written));
            }
        }
        let mut inner = self.inner.lock();
        self.reclaim(&mut inner);
        let mut starts: Vec<Start> = Vec::new();
        let mut entered = Words::NONE;
        if let Some(page) = inner.pages.get(&key) {
            self.add_entries(page.starts.entries(), &mut entered);
        }
        // `place` may have made room for others meanwhile. With the lock nobody does, nor changes the page, so this is asked once for all units.
        let is_overtaken =
            inner.changed.contains_key(&key.frame) || inner.recent.overtook(&key, since);
        for (ready, written) in all {
            let page = inner.pages.get(&key);
            let Some(page) = page.filter(|page| !page.asleep && !is_overtaken) else {
                has_room = false;
                break;
            };
            let notes = inner.noted() - inner.waiting();
            let is_much = notes >= inner.most_notes / 4 * 3;
            if is_much || starts.len() + page.starts.len() >= MOST_STARTS {
                has_room = false;
                break;
            }
            let its = ready.view.entries();
            if its.clone().all(|entry| entered.has(entry.word)) {
                continue;
            }
            let page = Some(page.numbers());
            if let Some((unit, ..)) = inner.place((key, page), ready, written, &mut starts) {
                inner.placed.of(unit.slot).is_right(since);
                its.for_each(|entry| entered.add(entry.word));
            }
        }
        // All at once, as each time the page gets a new list.
        inner.lead_to(&key, starts, 0);
        self.keep(&mut inner);
        has_room
    }

    /// Links the units of a page to one another and to what is there of others, as their first jumps would.
    pub fn link_page(&self, key: &Key) {
        /// So many units at one hold of the lock.
        const AT_ONCE: usize = 32;
        let mut inner = self.inner.lock();
        let Some(page) = inner.pages.get(key) else {
            return;
        };
        for slots in slots_of(&page.starts).chunks(AT_ONCE) {
            if inner.pages.get(key).is_none_or(|page| page.asleep) {
                return;
            }
            for &slot in slots {
                inner.link_own(key, slot, &self.moments);
            }
            self.keep_lists(&mut inner);
            inner = inner.give_way();
        }
    }

    /// Whether a program has written code to this frame itself since the kernel last said that its bytes are others: it told by an `ic ivau` of its
    /// own. Such code has other addresses and constants in each start, so nobody finds it again in the translation file.
    #[must_use]
    pub fn is_written(&self, frame: u64) -> bool {
        let first = frame & !(PAGE - 1);
        // Nearly always.
        !self.not_written.has(first) && self.inner.lock().written.contains_key(&first)
    }

    /// The digest of a page's words that came with its units, here or at another address, as long as it has some,
    /// and mostly also once they had to make room: until its frame changes. Someone may have changed the words
    /// since, so it says where to look for units, and not whether they are the right ones.
    #[must_use]
    pub fn digest(&self, key: &Key) -> Option<PageDigest> {
        // Nearly always it is that of the page itself.
        let page = self.records.at_place(key);
        let digest = page.and_then(|(number, life)| self.records.code(number)?.digest_in(life));
        if digest.is_some() {
            return digest;
        }
        if self.none_made_room.has(key.frame) && !self.records.has_frame(key.frame) {
            return None;
        }
        let inner = self.inner.lock();
        let digest = |page: &Page| self.records.code(page.code)?.digest();
        let first = first_of(key.frame);
        let same = |its_key: &Key| its_key.frame == key.frame;
        let pages = inner.pages.range(first..);
        let mut pages = pages.take_while(|(its_key, _)| same(its_key));
        pages.find_map(|(_, page)| digest(page)).or_else(|| {
            let gone = inner.made_room.get(&key.frame)?;
            gone.digest
        })
    }

    /// The runtime had to help the instruction `origin` for nothing but its address: an access with a tag in it, or a
    /// branch by a pointer that led elsewhere when its unit was made. True: the unit is dropped, as one made from now
    /// on is to do without help, and [`Cache::tagged`] says so.
    ///
    /// The first time it is only noted, as making a unit costs as much as helping some three times. A unit
    /// from before the word was in [`Cache::tagged`] is dropped at once.
    pub fn met(&self, origin: &Origin) -> bool {
        self.do_without_help(origin, false)
    }

    /// The same where the unit knew nothing yet of what it needs, so that there is no doubt: it is dropped the first time. In a
    /// later start, with the translation file, such a unit would take all others of its page along.
    pub fn met_unknown(&self, origin: &Origin) -> bool {
        self.do_without_help(origin, true)
    }

    fn do_without_help(&self, origin: &Origin, at_once: bool) -> bool {
        let frame = origin.key.frame;
        // A region counts its words through all of its pages, and `key` is the one that this word is in.
        let word = (origin.pc.wrapping_sub(origin.key.va_page) / 4) as u16;
        let mut inner = self.inner.lock();
        let words = inner.tagged.get(&frame);
        if words.is_none_or(|words| words.binary_search(&word).is_err()) {
            let at = frame + u64::from(word) * 4;
            // No address of an instruction is odd, and a place that was never used is 0.
            // Spread, as copies of a program have their words at the same offsets.
            let place = at.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (u64::BITS - MET.ilog2());
            let last = core::mem::replace(&mut inner.met[place as usize], at | 1);
            if last != at | 1 {
                if last != 0 {
                    regret::thrown(regret::Bound::Met, regret::hash(&[last]));
                }
                regret::needed(regret::Bound::Met, regret::hash(&[at | 1])).cost(0);
                if !at_once {
                    return false;
                }
            }
            let (now, most) = (inner.tagged.len(), inner.most_remembered());
            regret::filled(regret::Bound::Tagged, now as u64, most as u64);
            if now >= most
                && let Some(gone) = inner.tagged.remove_next()
            {
                regret::thrown(regret::Bound::Tagged, regret::hash(&[gone]));
            }
            regret::needed(regret::Bound::Tagged, regret::hash(&[frame])).cost(0);
            let words = inner.tagged.get_or_insert_with(frame, Vec::new);
            if let Err(at) = words.binary_search(&word) {
                words.insert(at, word);
            }
        }
        if inner.live(origin.unit).is_some() {
            // The page may go with it, and the file that has such a unit is told of it by the digest.
            inner.remember(&origin.key);
            self.cut(
                &mut inner,
                origin.key,
                Some(&[origin.unit.slot]),
                Why::Tagged,
            );
        }
        true
    }

    /// Writes to `to` the words of a frame of which [`Cache::met`] said true, in order. A unit is right
    /// without them.
    pub fn tagged(&self, frame: u64, to: &mut Vec<u16>) {
        to.clear();
        if self.not_tagged.has(frame) {
            return;
        }
        if let Some(words) = self.inner.lock().tagged.get(&frame) {
            to.extend(words);
        }
    }

    /// Adds to `to` the words of a page that its units can be entered at. Only for a vCPU that is not [away](Cache::away), and so for none that
    /// has no number here.
    pub fn known(&self, key: &Key, to: &mut Words) {
        let page = self.records.at_place(key);
        let Some(code) = page.and_then(|(number, _)| self.records.code(number)) else {
            return;
        };
        // They may be another page's by now. That is no harm, as a unit is right whatever `to` has.
        // SAFETY: the vCPU is not away, and what is read goes no further than this call.
        let starts = unsafe { code.starts() };
        self.add_entries(starts, to);
    }

    /// Where an exit goes. It answers for a dropped unit too.
    ///
    /// And the code there, if vCPU `cpu` may enter its page: then it has walked to it since it was last dropped, so it may go
    /// there without another walk, as by a link. The exit is linked to it, if it can be.
    ///
    /// It takes the lock only to link the exit, and waits for it only once some have come there without: a vCPU that comes
    /// again finds it as quickly, but one that comes for ever is to jump.
    ///
    /// # Safety
    ///
    /// This vCPU has just left a unit by that exit, and has not been [`Cache::quiet`] or away since.
    #[must_use]
    pub unsafe fn follow(&self, cpu: usize, exit: ExitId) -> Option<(u64, Option<Found>)> {
        let (level, at) = self.place_of(exit)?;
        // SAFETY: whoever frees the unit waits for this vCPU.
        let unit = unsafe { self.left.whose_exit(level, at) }?;
        // SAFETY: the area lives as long as the cache, and the stub was written before anybody knew of the unit.
        let word = unsafe { self.codes[level].word(at + EXIT_WORD) };
        let since = regret::now();
        let (ctx, pc) = (unit.ctx, unit.address(word.cast_signed()));
        // SAFETY: it is in a unit.
        if let Some(to) = unsafe { self.left.known(ctx, pc, self.may(cpu)) }
            .or_else(|| self.at_address(cpu, ctx, pc))
        {
            let place = (level, at);
            if let Some(mut inner) = self.lock_for(exit.0) {
                inner.know(to, since);
                inner.link(place, to, true, &self.moments);
                self.keep_lists(&mut inner);
            }
            return Some((pc, Some(to)));
        }
        Some((pc, None))
    }

    /// The level of an exit, and where its data is in that level's area.
    fn place_of(&self, exit: ExitId) -> Option<(usize, u32)> {
        (0..).zip(&self.codes).find_map(|(level, area)| {
            let at = u32::try_from(exit.0.checked_sub(area.run(0))?).ok()?;
            (at <= area.len() - (EXIT_LEN - EXIT_CALL)).then_some((level, at))
        })
    }

    /// The code of an address, if the vCPU may enter the page: it has found it by a walk since it was last dropped. A hot path, so
    /// without the lock.
    fn at_address(&self, cpu: usize, ctx: Ctx, pc: u64) -> Option<Found> {
        let mut found = None;
        self.records.with_address(ctx, pc, |code, life, key| {
            let word = ((pc - key.va_page) / 4) as u32;
            // Many programs may have a page of their own there, and this one has the mark of one alone: that is quicker to see.
            let run = Some(code.run()).filter(|&run| run != Code::OPEN);
            if found.is_none()
                && self.may(cpu)(run.filter(|&run| run != Code::ASLEEP))
                && let Some((run, to)) =
                    self.entries((code, life), |entries| self.entry(key, entries, word))
                && self.may(cpu)(run)
            {
                found = to;
            }
        });
        found
    }

    /// The run of a page, `None` if any vCPU may enter it, and what `its` finds among its entries. `None`: it is asleep, or its
    /// record, which had `life` when it was good for some key, is another's. A hot path, so without the lock.
    fn entries<T>(
        &self,
        (code, life): (&Code, u32),
        its: impl FnOnce(pages::Entries<'_>) -> T,
    ) -> Option<(Option<u32>, T)> {
        let run = code.run();
        if run == Code::ASLEEP {
            return None;
        }
        // SAFETY: the vCPU is not away, as it is to use what this returns before its next `quiet`.
        let found = its(unsafe { code.starts() });
        // Then all of this was so while the page was good for its key, and a unit that was found was awake: it falls asleep
        // before its generation is another, and before its page is somewhere else.
        let stays = code.run() == run && code.life() == life;
        stays.then_some(((run != Code::OPEN).then_some(run), found))
    }

    /// An entry of a page's unit, for whoever is not away, or has the lock.
    fn found(&self, key: &Key, start: &Start) -> Found {
        let area = &self.codes[level(key.ctx)];
        // SAFETY: the area lives as long as the cache, and the gate until every vCPU has been quiet.
        let gate = |Gate(gate)| behind_gate(gate, |at| unsafe { area.word(at) });
        Found {
            unit: UnitId {
                slot: start.slot,
                generation: self.left.generation(start.slot),
            },
            pc: key.pc(start.word()),
            host: area.run(start.way().unwrap_or_else(gate)),
        }
    }

    /// [`Cache::keep`] for lists alone that another one [took the place of](Inner::list): nearly always there are none.
    fn keep_lists(&self, inner: &mut Inner) {
        if !inner.replaced.is_empty() {
            self.keep(inner);
        }
    }

    /// Has what [`Inner::replaced`] names wait until every vCPU has been quiet.
    fn keep(&self, inner: &mut Inner) {
        /// So many bytes may wait for a moment that comes by itself. Each moment has every vCPU let go of its return stack.
        const MOST: usize = 1 << 17;
        let moment = self.moments.coming();
        for what in inner.replaced.drain(..) {
            inner.old.push_back((moment, what));
        }
        // If none has come since the first of them. Then all wait for one moment.
        let first = inner.old.front().map(|&(first, _)| first);
        if inner.old_bytes > MOST && first == Some(moment) {
            self.moments.next();
        }
        // What is left goes with the next `reclaim`.
        self.free_old(inner, &mut Frees::new().old);
    }

    /// Frees what a vCPU without the lock may have been reading, if all have been quiet since: so many, which go off. False if there are more.
    fn free_old(&self, inner: &mut Inner, left: &mut usize) -> bool {
        while let Some((moment, _)) = inner.old.front()
            && self.moments.passed(*moment)
        {
            if *left == 0 {
                return false;
            }
            *left -= 1;
            match inner.old.pop_front() {
                Some((_, Old::Page(number))) => inner.records.free(number),
                Some((_, Old::Starts(starts))) => inner.old_bytes -= starts.bytes(),
                None => {}
            }
        }
        true
    }

    /// Whether vCPU `cpu` may go to the code of a page without a walk: the mark says it for one that has a number.
    fn may(&self, cpu: usize) -> impl Fn(Option<u32>) -> bool {
        move |number| match (&self.runs, number) {
            (Some(runs), Some(number)) => runs.has(cpu, number),
            _ => true,
        }
    }

    /// Makes an exit jump to `to`, by a gate unless whoever may be in the one may be in the other. False, and nothing changes, if
    /// either unit is gone, `to` is not where the exit goes, or somebody else has the lock and few have come before.
    pub fn link(&self, exit: ExitId, to: Found) -> bool {
        let Some(place) = self.place_of(exit) else {
            return false;
        };
        let Some(mut inner) = self.lock_for(exit.0) else {
            return false;
        };
        let linked = inner.link(place, to, true, &self.moments);
        if linked {
            inner.know(to, regret::now());
        }
        self.keep_lists(&mut inner);
        linked
    }

    /// The lookup table for a context, made when first asked for, the same for all programs: what is in it leads to gates, which
    /// ask who may enter. `None` if there is no room: [`Cache::drop_table`] makes some.
    #[must_use]
    pub fn table(&self, ctx: Ctx) -> Option<Table> {
        loop {
            match self.begin_table(ctx) {
                Lookups::Unfinished => {}
                Lookups::There(table) => return Some(table),
                Lookups::Full => return None,
            }
        }
    }

    /// The same, but makes a part of it at most: whoever asks does so again until it is there, and may see to other things in between. The
    /// table of a program has 5 MiB, and where the host has to find each page of that, or is short of memory, it takes tens of milliseconds
    /// or more.
    #[must_use]
    pub fn begin_table(&self, ctx: Ctx) -> Lookups {
        let mut inner = self.inner.lock();
        loop {
            let table = inner.table(ctx);
            if !matches!(table, Lookups::Full) || !self.reclaim(&mut inner) {
                return table;
            }
        }
    }

    /// How often a drop may have taken tables away. Read after a `quiet`: a [`Table`] that was asked for after the
    /// same number was read is still good.
    #[must_use]
    pub fn tables_dropped(&self) -> u64 {
        orders::step();
        self.tables_dropped.0.load(Ordering::SeqCst)
    }

    /// The host address that translated code would find for `pc` in a lookup table, if there is one. It is
    /// good for as long as that code's own finds are: until this vCPU's next `quiet`.
    #[must_use]
    pub fn look_up(&self, table: Table, pc: u64) -> Option<u64> {
        self.look_up_at(table.ctx, table.at, table.mask, pc)
    }

    /// The same in the second table.
    #[must_use]
    pub fn look_up_second(&self, table: Table, pc: u64) -> Option<u64> {
        self.look_up_second_at(table.second, table.second_mask, pc)
    }

    /// The same by `second` and `second_mask`. Only EL0 has a second table.
    #[must_use]
    pub fn look_up_second_at(&self, at: u64, mask: u64, pc: u64) -> Option<u64> {
        let at = at.wrapping_add(second_offset(pc, mask));
        // SAFETY: as in `look_up_at`.
        let entry = unsafe { self.entries[0].load(at) }?;
        (entry.pc == pc).then_some(entry.host)
    }

    /// The same by `lookup` and `lookup_mask`, for whoever has no [`Table`] at hand.
    #[must_use]
    pub fn look_up_at(&self, ctx: Ctx, at: u64, mask: u64, pc: u64) -> Option<u64> {
        let at = at.wrapping_add(pc << 2 & mask);
        // SAFETY: the area is this cache's, and lives as long.
        let entry = unsafe { self.entries[level(ctx)].load(at) }?;
        (entry.pc == pc).then_some(entry.host)
    }

    /// Writes `to` into a lookup table. False, and nothing changes, if the unit or the table is gone
    /// or the unit is of another context, or if somebody else has the lock and few have come before: the vCPU can go there without.
    pub fn enter(&self, table: Table, to: Found) -> bool {
        let Some(mut inner) = self.lock_for(to.pc) else {
            return false;
        };
        let is_there = inner.enter(table, to, regret::now());
        self.keep_lists(&mut inner);
        is_there
    }

    /// The code of an address that a vCPU goes to, as [`Cache::follow`] finds it. Its `table` leads there from then on, unless
    /// somebody else has the lock and few have come before.
    ///
    /// # Safety
    ///
    /// This vCPU is not away, and what is returned is of no use to it after its next [`Cache::quiet`].
    #[must_use]
    pub unsafe fn follow_in(&self, cpu: usize, table: Table, pc: u64) -> Option<Found> {
        let since = regret::now();
        // SAFETY: the caller's word.
        if let Some(to) = unsafe { self.left.known(table.ctx, pc, self.may(cpu)) }
            .or_else(|| self.at_address(cpu, table.ctx, pc))
        {
            // A vCPU that comes from elsewhere asks for what most often is there.
            let is_there = |host| self.past_gate(table.ctx, host) == to.host;
            if !self.look_up(table, pc).is_some_and(is_there)
                && let Some(mut inner) = self.lock_for(pc)
            {
                inner.enter(table, to, since);
                self.keep_lists(&mut inner);
            }
            return Some(to);
        }
        None
    }

    /// Where the way leads that a lookup table has: to a unit, or through the gate in front of it. For that of a region it is the page's
    /// own unit.
    fn past_gate(&self, ctx: Ctx, way: u64) -> u64 {
        if self.runs.is_none() {
            return way;
        }
        let area = &self.codes[level(ctx)];
        let gate = way.wrapping_sub(area.run(0)) as u32;
        // SAFETY: the area lives as long as the cache, and the gate until every vCPU has been quiet since it left the table.
        let load = |at| unsafe { area.word(at) };
        let gate = beside_region(gate, load).unwrap_or(gate);
        area.run(behind_gate(gate, load))
    }

    /// The lock, to note where something leads that a vCPU was asked for, or `None` if somebody has it. The vCPU can go on without
    /// that, but then it is asked again, and with many who are there is always somebody who has the lock: so it waits if it was
    /// put off some times for the same.
    fn lock_for(&self, what: u64) -> Option<Guard<'_, Inner>> {
        let inner = self.inner.try_lock();
        inner.or_else(|| {
            self.busy.fetch_add(1, Ordering::Relaxed);
            self.put_off.is_enough(what).then(|| self.inner.lock())
        })
    }

    /// The bytes of a frame may have changed (`ic ivau`): what was made from it is not found any more
    /// before [`Cache::compare`] has said that it is still right.
    pub fn drop_frame(&self, frame: u64) -> Moment {
        self.drop_frames(frame..=frame)
    }

    /// The same for every frame that begins in a range.
    pub fn drop_frames(&self, frames: RangeInclusive<u64>) -> Moment {
        let (first, last) = (first_of(*frames.start()), *frames.end());
        self.drop_pages(&Dropped::Frames(frames), |inner, after| {
            let from = after.map_or(Bound::Included(first), Bound::Excluded);
            let mut keys = inner.pages.range((from, Bound::Unbounded));
            keys.next()
                .map(|(&key, _)| key)
                .filter(|key| key.frame <= last)
        })
    }

    /// Bytes changed, nobody says where (`ic iallu`): drops each unit whose words are no longer the ones it was
    /// made from. `read` copies those of a page from the given one on, or says that it can't. Every page
    /// copied before this has to be copied again.
    pub fn drop_changed(&self, mut read: impl FnMut(&Key, u32, &mut [u32]) -> bool) -> Moment {
        let mut page = vec![0; PAGE as usize / 4];
        let mut inner = self.inner.lock();
        // First, so that a unit placed from here on is made of a copy taken from here on.
        inner.recent.note(self.moments.next(), Dropped::Everything);
        inner.made_room.clear();
        inner.tagged.clear();
        inner.splits.clear();
        let (mut from, mut all) = (0, Vec::with_capacity(CHANGED_AT_ONCE));
        loop {
            self.reclaim(&mut inner);
            let to = inner.placed.len().min(from + COMPARED_AT_ONCE);
            for slot in from as u32..to as u32 {
                let live = inner.placed[slot].is_live();
                let changed = inner.placed.get(slot).filter(|_| live);
                let changed = changed.and_then(|unit| {
                    let (source, since) = (unit.notes().source, self.moments.now());
                    let read = source.ranges().all(|(start, end)| {
                        let words = page.get_mut(start as usize..end as usize);
                        words.is_some_and(|words| read(&unit.key(), start, words))
                    });
                    let is_changed = !read || !source.is_of(&page);
                    if !is_changed {
                        unit.is_right(since);
                    }
                    is_changed.then_some(slot)
                });
                all.extend(changed);
            }
            let is_end = to == inner.placed.len();
            if is_end || all.len() + COMPARED_AT_ONCE > CHANGED_AT_ONCE {
                inner = self.cut_changed(inner, &mut all);
            }
            if is_end && to == inner.placed.len() {
                // Which of the units that others dropped meanwhile had changed, nobody knows.
                return inner.last_retired(&Dropped::Everything, &self.moments);
            }
            from = to;
            inner = inner.give_way();
        }
    }

    /// Cuts off the units in some slots, each page's together. Others had the lock since these were looked at, but a unit too many that
    /// goes is only made again.
    fn cut_changed<'a>(
        &'a self,
        mut inner: Guard<'a, Inner>,
        all: &mut Vec<u32>,
    ) -> Guard<'a, Inner> {
        let page = |inner: &Inner, slot: u32| inner.placed[slot].page;
        all.sort_unstable_by_key(|&slot| (page(&inner, slot), slot));
        while let Some(&last) = all.last() {
            let number = page(&inner, last);
            let first = all.iter().rposition(|&slot| page(&inner, slot) != number);
            let mut slots = all.split_off(first.map_or(0, |at| at + 1));
            slots.retain(|&slot| inner.placed[slot].is_live());
            slots.sort_unstable();
            if let Some(&slot) = slots.first() {
                let key = inner.placed.of(slot).key();
                self.cut(&mut inner, key, Some(&slots), Why::Changed);
            }
            inner = inner.give_way();
        }
        inner
    }

    /// Drops the pages that have slept for longest, so that there is room for units of a page once every vCPU has been
    /// quiet since the moment returned. What still waits for that counts as room. It is a 64th of all, and twice as much for each of
    /// `tries`, the times that this was not enough for the same unit, up to an eighth.
    ///
    /// For `len` bytes of code in one piece, if that many were [missing](PlaceError::Full), it is only what lies in the way, for the first
    /// tries, and what gets free there is held for a unit of this page and length.
    ///
    /// With gigabytes of room a 64th is thousands of pages, and some milliseconds. So if `is_called` says that something else waits for
    /// the vCPU, less goes, and it is to call this again behind that: what went counts. It is asked after each page, with no lock held.
    pub fn make_room(
        &self,
        key: &Key,
        len: u32,
        tries: u32,
        is_called: &mut dyn FnMut() -> bool,
    ) -> Moment {
        let bite = BITE.saturating_sub(tries).max(LARGEST_BITE);
        let bite = |of: usize| (of >> bite).max(1);
        let mut inner = self.inner.lock();
        if len > 0 && tries < STRETCHES {
            match self.make_stretch(inner, key, len, is_called) {
                Ok(moment) => return moment,
                Err(guard) => inner = guard,
            }
        }
        let has_runs = inner.runs.as_ref().is_none_or(Names::has_left);
        if !has_runs || !inner.records.has_left() {
            let enough = inner.pages.len().saturating_sub(bite(inner.pages.len()));
            let lacks = |inner: &Inner, _| inner.pages.len() > enough;
            // The kernel has them too, and may have all.
            return self.drop_oldest(inner, 0..2, Why::Notes, lacks, is_called);
        }
        // Which of the two ran out. Notes are those of both levels. Others may free meanwhile what goes here, so it is not what waits for
        // that which says whether it is enough.
        let most = inner.most_notes - bite(inner.most_notes);
        let is_much = |inner: &Inner| inner.noted() - inner.waiting() > most;
        if is_much(&inner) {
            let lacks = |inner: &Inner, _| is_much(inner);
            return self.drop_oldest(inner, 0..2, Why::Notes, lacks, is_called);
        }
        let level = level(key.ctx);
        let enough = bite(inner.code[level].area.len() as usize) as u64;
        let waits = u64::from(inner.unfreed[level]);
        let lacks = |_: &Inner, went| waits + went < enough;
        self.drop_oldest(inner, level..level + 1, Why::Code, lacks, is_called)
    }

    /// A vCPU that was to go on has done something first, since [then](regret::locks::clock).
    #[inline(never)]
    pub fn took(&self, what: Took, since: u64) {
        let now = locks::clock();
        self.longest[what as usize].note(now.saturating_sub(since), locks::Place::NOWHERE, now);
    }

    /// For how many cycles one did so at the longest since this was last asked, and when that was over.
    pub fn longest(&self, what: Took) -> (u64, u64) {
        let (cycles, _, until) = self.longest[what as usize].take();
        (cycles, until)
    }

    /// How full it is.
    pub fn room(&self) -> RoomLeft {
        let inner = self.inner.lock();
        let percent = |what, level| {
            let (stays, most) = (inner.stays(what, level), inner.most(what, level));
            stays as u64 * 100 / (most as u64).max(1)
        };
        RoomLeft {
            code: [0, 1].map(|level| percent(Why::Code, level)),
            notes: percent(Why::Notes, 0),
            gone: [Why::Notes, Why::Code].map(|why| inner.gone[why as usize]),
            back: inner.back,
            soon: inner.watch.soon,
        }
    }

    /// Drops some pages if less than a 32nd of the room is left, or frees some of what went. Whether there was any. For a vCPU
    /// without work, so that those that have some find room. While one does, others are told that there is none.
    ///
    /// Its own timer waits meanwhile, so it doesn't wait for a lock whose holder stands still, and leaves it to whoever else wants it. If
    /// nobody finds the time, those that need room make it.
    pub fn make_room_ahead(&self) -> bool {
        if !self.is_short.load(Ordering::Relaxed) || self.has_helper.swap(true, Ordering::Relaxed) {
            return false;
        }
        let mut did = false;
        if let Some(mut inner) = self.inner.lock_soon() {
            for _ in 0..PAGES_AHEAD {
                if !self.make_a_little_room(&mut inner) {
                    self.is_short.store(false, Ordering::Relaxed);
                    break;
                }
                did = true;
                if inner.is_wanted() {
                    break;
                }
            }
        }
        self.has_helper.store(false, Ordering::Relaxed);
        did
    }

    /// Whether there was any to make.
    fn make_a_little_room(&self, inner: &mut Inner) -> bool {
        self.reclaim(inner)
            || [0, 1].into_iter().any(|level| {
                self.tire(inner, level);
                self.drop_ahead(inner, level, BITE - 1, 1)
            })
    }

    /// Drops up to so many pages that sleep, as long as there is less room left for those of this level than one share of two to a power.
    /// Nobody waits for that: the memory is free by the time that somebody needs it.
    fn drop_ahead(&self, inner: &mut Inner, level: usize, share: u32, most: usize) -> bool {
        let mut did = false;
        for (what, levels) in [(Why::Notes, 0..2), (Why::Code, level..level + 1)] {
            for _ in 0..most {
                let all = inner.most(what, level);
                let left = all.saturating_sub(inner.stays(what, level));
                if left < all >> (BITE - 1) {
                    self.is_short.store(true, Ordering::Relaxed);
                }
                if left >= all >> share {
                    break;
                }
                let Some(key) = inner.oldest(levels.clone(), 0, |_| false) else {
                    break;
                };
                did = true;
                // One on trial is awake. It is named again until it has gone.
                if inner.thin(&key, LINKS_AT_ONCE, false) {
                    continue;
                }
                inner.remember(&key);
                self.cut(inner, key, None, what);
            }
        }
        did
    }

    /// The same for the host: gives back a 64th of the bytes that notes may take, though there may be room for
    /// more of them. [`Cache::free`] frees them after that moment. As in [`Cache::make_room`], less goes if the vCPU is called.
    pub fn give_back(&self, is_called: &mut dyn FnMut() -> bool) -> Moment {
        let inner = self.inner.lock();
        let much = (inner.most_notes >> BITE).max(1);
        self.drop_noted(inner, much, is_called)
    }

    /// Frees all that was dropped and that no vCPU can be in any more. Else it goes by and by, as units are placed.
    pub fn free(&self) {
        let mut inner = self.inner.lock();
        while self.reclaim(&mut inner) {
            inner = inner.give_way();
        }
    }

    fn drop_noted(
        &self,
        inner: Guard<'_, Inner>,
        enough: usize,
        is_called: &mut dyn FnMut() -> bool,
    ) -> Moment {
        let lacks = |inner: &Inner, _| inner.waiting() < enough;
        self.drop_oldest(inner, 0..2, Why::Notes, lacks, is_called)
    }

    /// Has a few pages sleep that have been awake for longest, if there is little room left. Who still uses one wakes it, and then it
    /// goes last. So what makes room is what nobody has used for as long as pages sleep. Marks alone don't tell: a page that is used
    /// all the time is asked for once.
    ///
    /// One with many links from others falls asleep once few are left, and has more cut at each try.
    fn tire(&self, inner: &mut Inner, level: usize) {
        for (what, levels) in [(Why::Notes, 0..2), (Why::Code, level..level + 1)] {
            for _ in 0..inner.too_few_sleep(what, levels.clone()).min(TIRED) {
                let Some(key) = inner.awake_longest(levels.clone(), LOOKS, |_| false) else {
                    break;
                };
                if !inner.thin(&key, LINKS_AT_ONCE, false) {
                    self.put_to_sleep(inner, key);
                }
            }
        }
    }

    /// As [`Cache::cut_oldest`]. Returns when they are free.
    fn drop_oldest(
        &self,
        inner: Guard<'_, Inner>,
        levels: core::ops::Range<usize>,
        why: Why,
        lacks: impl Fn(&Inner, u64) -> bool,
        is_called: &mut dyn FnMut() -> bool,
    ) -> Moment {
        let (inner, _) = self.cut_oldest(inner, levels, why, lacks, is_called);
        self.all_free(&inner)
    }

    /// Drops the pages of these levels that [`Inner::oldest`] names, while `lacks` says that it isn't enough, given the bytes of code that
    /// went, or until the vCPU is called. Whether it was, before there was enough.
    fn cut_oldest<'a>(
        &self,
        mut inner: Guard<'a, Inner>,
        levels: core::ops::Range<usize>,
        why: Why,
        lacks: impl Fn(&Inner, u64) -> bool,
        is_called: &mut dyn FnMut() -> bool,
    ) -> (Guard<'a, Inner>, bool) {
        // When somebody asked for a page last doesn't tell: one that is run all the time is asked for once. So those that a vCPU has the
        // mark of go last.
        let is_run = |number| {
            let runs = self.runs.as_ref();
            runs.is_some_and(|runs| !runs.is_unused(number, &self.moments))
        };
        let (mut passed_by, mut went, mut notes) = (0, 0, 0);
        let (mut steps, mut stops) = (Steps::begin(), false);
        let mut begun: Option<Key> = None;
        while !stops && lacks(&inner, went) {
            let awake: usize = inner.by_age[0][levels.clone()]
                .iter()
                .map(BTreeMap::len)
                .sum();
            let has_more = passed_by < awake;
            let begun_with = begun.take().filter(|key| inner.pages.contains_key(key));
            let next = match begun_with {
                None if has_more => inner.oldest(levels.clone(), LOOKS, is_run),
                None => inner.oldest(levels.clone(), usize::MAX, |_| false),
                goes_on => goes_on,
            };
            match next {
                // Thousands may lead to one, and all others wait for the lock while those are cut.
                Some(key) if inner.thin(&key, LINKS_AT_ONCE, false) => {
                    begun = Some(key);
                    steps.done += 1;
                }
                Some(key) => {
                    inner.remember(&key);
                    let (before, noted) = (inner.unfreed, inner.unfreed_notes);
                    self.cut(&mut inner, key, None, why);
                    let level = level(key.ctx);
                    went += u64::from(inner.unfreed[level] - before[level]);
                    notes += inner.unfreed_notes - noted;
                    steps.done += 1;
                }
                None if has_more => passed_by += LOOKS,
                None => break,
            }
            (inner, stops) = inner.give_way_and(|| steps.are_enough() && is_called());
        }
        if matches!(why, Why::Code) {
            inner.note_go(0, went);
        }
        inner.most_notes_at_once = inner.most_notes_at_once.max(notes);
        let is_short = stops && lacks(&inner, went);
        (inner, is_short)
    }

    /// When all that was dropped is free.
    fn all_free(&self, inner: &Inner) -> Moment {
        let last = inner.retired.back();
        let last = last.map_or(Moment::PAST, |&(moment, _)| moment);
        // What waits there counts as room too. Its moment may be one that is to come yet.
        match inner.old.back() {
            Some(&(moment, _)) if moment == self.moments.coming() => self.moments.next(),
            Some(&(moment, _)) => last.max(moment),
            None => last,
        }
    }

    /// Takes a lookup table out of use, that which was asked for longest ago of those for the level of `ctx`, so that there is room
    /// for another once every vCPU has been quiet after the moment returned. Each vCPU asks for its own again after a
    /// `quiet`, and it fills by itself.
    pub fn drop_table(&self, ctx: Ctx) -> Moment {
        let mut inner = self.inner.lock();
        let level = level(ctx);
        let table = inner.take_oldest_table(level);
        orders::step();
        self.tables_dropped.0.fetch_add(1, Ordering::SeqCst);
        let moment = self.moments.next();
        if let Some(Lookup { at, .. }) = table {
            let len = inner.table_len + inner.second_of(level);
            let table = Retired::Table { level, at, len };
            inner.retired.push_back((moment, table));
        }
        moment
    }

    /// Puts the pages to sleep that `next` names, each the first after the one it is given. Returns the
    /// moment every vCPU must be quiet after: that of the last unit cut or put to sleep that `dropped`
    /// is for. It may have been earlier, for another reason, with a vCPU still in it.
    fn drop_pages(
        &self,
        dropped: &Dropped,
        next: impl Fn(&Inner, Option<Key>) -> Option<Key>,
    ) -> Moment {
        let mut inner = self.inner.lock();
        let moment = self.moments.next();
        if let Dropped::Frames(frames) = dropped {
            inner.forget(frames);
            let first = frames.start() & !(PAGE - 1);
            while let Some((&frame, ())) = inner.written.range(first..=*frames.end()).next() {
                inner.written.remove(frame);
            }
        }
        // First: a unit placed from here on was translated after the change this drop is for.
        inner.recent.note(moment, dropped.clone());
        // A kernel says it of each line of a page.
        if let Dropped::Frames(frames) = dropped
            && frames.start() == frames.end()
            && let Some(changed) = inner.changed.get_mut(*frames.start())
            && changed.all_asleep
        {
            changed.since = moment;
            return inner.last_retired(dropped, &self.moments);
        }
        let (mut last, mut passed_by) = (None, 0);
        // The note about the last page's frame that has been there since the drop came to it. Without one somebody
        // has compared it meanwhile, and pages of it may be awake again.
        let mut noted = None;
        loop {
            self.reclaim(&mut inner);
            let to = next(&inner, last);
            // As in `find_by`. While the lock is given up the page may go, or fall asleep, and there is no second look at it below.
            if let Some(key) = &to
                && inner.pages.get(key).is_some_and(|page| !page.asleep)
                && inner.thin(key, LINKS_AT_ONCE, false)
            {
                inner = inner.give_way();
                continue;
            }
            if let (Dropped::Frames(_), Some(Key { frame, .. })) = (dropped, last)
                && to.is_none_or(|key| key.frame != frame)
                && let Some(changed) = inner.changed.get_mut(frame)
            {
                changed.all_asleep |= noted == Some(changed.number);
            }
            let Some(key) = to else {
                return inner.last_retired(dropped, &self.moments);
            };
            let first = last.is_none_or(|last| last.frame != key.frame);
            last = Some(key);
            if let Dropped::Frames(_) = dropped {
                let inner = &mut *inner;
                if let Some(code) = inner.code_at(&key) {
                    code.set_digest(None);
                }
                let changed = inner.changed.get_or_insert_with(key.frame, || {
                    inner.ages += 1;
                    Changed {
                        number: inner.ages,
                        since: moment,
                        all_asleep: false,
                    }
                });
                // Another drop of it may have begun since this one.
                changed.since = changed.since.max(moment);
                noted = (first || noted == Some(changed.number)).then_some(changed.number);
            }
            if inner.pages.get(&key).is_some_and(|page| page.asleep) {
                passed_by += 1;
                if passed_by % COMPARED_AT_ONCE != 0 {
                    continue;
                }
            } else {
                self.put_to_sleep(&mut inner, key);
            }
            inner = inner.give_way();
        }
    }

    /// Cuts off a page that is awake, for whoever does not find it again by a walk.
    fn put_to_sleep(&self, inner: &mut Inner, key: Key) {
        let (number, wide) = (inner.number(&key), inner.wide(&key));
        let sleeps = inner.sleep(&key);
        self.retire_regions(inner);
        self.keep_lists(inner);
        if sleeps {
            inner.places.parts.add(key.va_page);
            // When all is written, as for a cut. There is nothing to free then.
            let moment = self.moments.next();
            if let Some(number) =
                number.and_then(|number| inner.leave(number, &key, &[], &self.moments))
            {
                inner.retired.push_back((moment, Retired::Number(number)));
            }
            if let Some(page) = inner.pages.get_mut(&key) {
                page.slept = moment;
            }
            inner.slept += 1;
            let slept = Retired::Units(key, NONE, wide);
            inner.retired.push_back((moment, slept));
        } else {
            self.cut(inner, key, None, Why::Dropped);
        }
    }

    /// Cuts off the units of a key, or those in some slots, in order. All that go for one reason go at once: each time the page gets a new
    /// list of its entries, and the old one, of up to some hundred KiB, waits until every vCPU has been quiet.
    fn cut(&self, inner: &mut Inner, key: Key, only: Option<&[u32]>, why: Why) {
        let is_for_room = matches!(why, Why::Notes | Why::Code);
        self.cut_for(inner, key, only, why, is_for_room.then_some(Went::Oldest));
    }

    /// The same, and why it went if that was to make room.
    fn cut_for(
        &self,
        inner: &mut Inner,
        key: Key,
        only: Option<&[u32]>,
        why: Why,
        went: Option<Went>,
    ) {
        let wide = inner.wide(&key);
        // Before the page itself goes: it may still be run.
        inner.places.parts.add(key.va_page);
        // Its words are as they were, and so are the others'.
        let is_split = matches!(why, Why::Split | Why::Code);
        let owed = inner.pages.get(&key).map_or(0, |page| page.owed);
        let (first, units, number) = inner.cut(&key, only, is_split, went, &self.moments);
        self.retire_regions(inner);
        self.keep(inner);
        inner.gone[why as usize] += units as u64;
        if went.is_some() {
            inner.owe(&key, units as u32, owed);
        }
        // When every cut is written.
        let moment = self.moments.next();
        inner
            .retired
            .push_back((moment, Retired::Units(key, first, wide)));
        if let Some(number) = number {
            inner.retired.push_back((moment, Retired::Number(number)));
        }
    }

    /// Frees the memory of the units dropped first, one page's, if every vCPU has been quiet since.
    /// Whoever drops a page or places a unit calls this, so what waits to be freed does not pile up.
    ///
    /// Much of what waits frees nothing, and thousands may have waited for one moment. All others wait for the lock meanwhile, so it is
    /// no more than [`AT_ONCE`] of each kind; whoever has nothing to do goes on with the rest. True as long as there may be more to do.
    fn reclaim(&self, inner: &mut Inner) -> bool {
        self.free_some(inner, &mut Frees::new()) != Freed::Nothing
    }

    /// The same for whoever cannot go on without, and calls it again until there is enough: `frees` is for all of these calls. No interrupt
    /// reaches the vCPU meanwhile. `len` is what [`PlaceError::Full`] says if there is nothing more, and as many bytes are freed at once if so
    /// many wait: what lies in the way of a long unit is of nearly as many pages as units, and the lock would be asked for once for each.
    fn free_more(&self, inner: &mut Inner, frees: &mut Frees, len: u32) -> Result<(), PlaceError> {
        if frees.is_over {
            return Err(PlaceError::Later);
        }
        let before = inner.unfreed;
        let mut has_freed = false;
        loop {
            match self.free_some(inner, frees) {
                Freed::Some => has_freed = true,
                Freed::Nothing if has_freed => break,
                Freed::Nothing => return Err(PlaceError::Full(len)),
                // Maybe that was enough.
                Freed::Little => {
                    frees.is_over = true;
                    break;
                }
            }
            let of_level = |level: usize| before[level].saturating_sub(inner.unfreed[level]);
            if of_level(0) + of_level(1) >= len {
                break;
            }
        }
        Ok(())
    }

    fn free_some(&self, inner: &mut Inner, frees: &mut Frees) -> Freed {
        // Apart from the units, which would wait for all of these otherwise while others need their room.
        let is_old_through = self.free_old(inner, &mut frees.old);
        let (mut is_through, mut has_freed) = (true, false);
        while !has_freed
            && let Some((moment, first)) = inner.retired.front()
            && self.moments.passed(*moment)
        {
            if frees.others == 0 {
                is_through = false;
                break;
            }
            has_freed = matches!(first, Retired::Table { .. })
                || matches!(first, Retired::Units(_, slot, _) if *slot != NONE);
            is_through = inner.reclaim_first(&mut frees.others, &self.moments);
            if !is_through {
                break;
            }
        }
        is_through &= is_old_through;
        if cfg!(test) || inner.noted() > inner.most_notes / 4 * 3 {
            inner.gather_links(GATHERED);
        }
        if !is_through {
            self.is_short.store(true, Ordering::Relaxed);
        }
        match (has_freed, is_through) {
            (true, _) => Freed::Some,
            (false, false) => Freed::Little,
            (false, true) => Freed::Nothing,
        }
    }

    /// [`Tally::taken_over`] alone. The rest of a tally goes through all there is, and the histories ask at the end of each order.
    #[must_use]
    pub fn taken_over(&self) -> u64 {
        self.inner.lock().taken_over
    }

    /// How full it is, and why units have gone since the start.
    pub fn tally(&self) -> Tally {
        let runs = self.runs.as_ref();
        let (marked, asks) = runs.map_or_else(Default::default, |runs| runs.tally());
        let [of_runs, of_vcpus] = runs.map_or_else(Default::default, |runs| runs.waited());
        let inner = self.inner.lock();
        let gone = |why: Why| inner.gone[why as usize];
        Tally {
            units: inner.units as u64,
            pages: inner.pages.len() as u64,
            asleep: inner.by_age[1].iter().map(|pages| pages.len() as u64).sum(),
            notes: inner.noted() as u64,
            most_notes: inner.most_notes as u64,
            code: inner.code.each_ref().map(Pool::taken),
            most_code: inner.code.each_ref().map(|pool| pool.area.len().into()),
            tables: inner.tables.each_ref().map(Pool::taken),
            most_tables: inner.tables.each_ref().map(|pool| pool.area.len().into()),
            slept: inner.slept,
            split: inner.runs.as_ref().map_or([0; 2], |runs| runs.split),
            asks,
            given_back: runs.map_or_else(Default::default, |runs| runs.given_back()),
            marked,
            unmarked: runs.map_or(0, |runs| runs.unmarked.load(Ordering::Relaxed)),
            looked: runs.map_or_else(Default::default, |runs| Runs::read(&runs.looked)),
            named: runs.map_or_else(Default::default, |runs| Runs::read(&runs.named)),
            aged: runs.map_or_else(Default::default, |runs| Runs::read(&runs.aged)),
            waited: [self.inner.waited(), of_runs, of_vcpus],
            taken_over: inner.taken_over,
            guesses: inner.sites.told,
            copies: inner.copies,
            returns: self
                .returns
                .each_ref()
                .map(|count| count.load(Ordering::Relaxed)),
            links: [
                inner.linking[0],
                inner.linking[1],
                inner.linking[2],
                inner.linking[3],
                self.busy.load(Ordering::Relaxed),
            ],
            gone_for_notes: gone(Why::Notes),
            gone_for_code: gone(Why::Code),
            largest_go: inner.largest_go,
            most_notes_at_once: inner.most_notes_at_once,
            changed: gone(Why::Changed),
            tagged: gone(Why::Tagged),
            dropped: gone(Why::Dropped),
            soon: inner.watch.soon,
        }
    }

    /// What takes how many of the bytes that [`Tally::notes`] says, by name. What units' own notes are made of only if that is counted.
    pub fn notes_by_part(&self) -> impl Iterator<Item = (&'static str, u64)> + use<> {
        let inner = self.inner.lock();
        let units = image::PARTS.into_iter().zip(inner.parts);
        let runs = inner.runs.as_ref().map_or(0, Names::bytes);
        let (all, own) = (inner.noted(), inner.parts.iter().sum::<usize>());
        let others = [
            ("trees of free code", inner.free_notes()),
            ("pages", inner.pages.len() * PAGE_NOTES),
            ("slots, and whose code is where", inner.placed.bytes()),
            ("what is known of units", inner.units * placed::KEPT),
            ("links", inner.links.bytes()),
            ("pages' records", inner.records.bytes()),
            ("runs", runs),
            ("what comes again soon", inner.watch.bytes()),
            (
                "waiting",
                inner.retired.bytes() + inner.old.bytes() + inner.old_bytes,
            ),
        ];
        let known = own + others.iter().map(|(_, bytes)| bytes).sum::<usize>();
        let entries = ("pages' lists of entries", all.saturating_sub(known));
        let parts = units.chain(others).chain([entries]);
        parts
            .map(|(name, bytes)| (name, bytes as u64))
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// This vCPU is in no translated code, and its return stacks are empty.
    pub fn quiet(&self, cpu: usize) {
        self.moments.quiet(cpu);
    }

    /// The same, and it runs no translated code and uses nothing of the cache until its next
    /// [`Cache::quiet`], so nobody waits for it.
    pub fn away(&self, cpu: usize) {
        self.moments.away(cpu);
    }

    /// Whether it has said so and not been quiet since. Then nobody waits for it, and it must be in no translated code.
    #[must_use]
    pub fn is_away(&self, cpu: usize) -> bool {
        self.moments.is_away(cpu)
    }

    /// Whether every vCPU has been quiet since `moment`, so that the memory of what was dropped then may be used again.
    ///
    /// Not for what a `TLBI` returns for marks: that is for [`Cache::let_go`].
    #[must_use]
    pub fn passed(&self, moment: Moment) -> bool {
        assert!(
            moment != Moment::MARKED,
            "a moment that says nothing of others"
        );
        self.moments.passed(moment)
    }

    /// This vCPU is about to go into translated code, and has found where. It has a full barrier next, and then asks
    /// [`Cache::missed`].
    pub fn go_in(&self, cpu: usize) {
        self.moments.go_in(cpu);
        self.fresh.take_in(cpu);
    }

    /// The latest moment that somebody waits for, or has, if this vCPU was not quiet since. Nobody waits for this one, so
    /// it goes into no unit that it took from the cache before, but to do the rest of an instruction.
    ///
    /// What was dropped to make room is not among these until it is waited for. If that kept vCPUs out as well, those that
    /// have room for one of them alone would take it from each other for ever, and none would run an instruction.
    #[must_use]
    pub fn missed(&self, cpu: usize) -> Option<Moment> {
        self.moments.missed(cpu)
    }

    /// This vCPU has come out of translated code. What it was in stays as it is until it is quiet.
    pub fn come_out(&self, cpu: usize) {
        self.moments.come_out(cpu);
    }

    /// How often vCPUs have gone into translated code and come out of it, all together; `None` while one is there. Between two answers that
    /// are the same none was.
    #[must_use]
    pub fn ways_in_and_out(&self) -> Option<u64> {
        self.moments.ways()
    }

    /// Whether nobody runs what was dropped at `moment`, nor will: what a `dsb` waits for. No as well if it has somebody to ask so that
    /// a page can be used again. Whoever waits by this alone never has them asked: [`Cache::who_is_behind`] says whom to interrupt.
    #[must_use]
    pub fn let_go(&self, moment: Moment) -> bool {
        self.moments.behind(moment).0 == 0
            && (moment == Moment::PAST || !self.moments.asks_for_wanted())
    }

    /// The vCPUs that [`Cache::let_go`] says no for, a bit for each, and the moment that each of them [is behind](Cache::is_behind) until it
    /// has let go. A `TLBI` for code takes marks, and only those that lost one are among them, and now and then those that keep a page from
    /// being used again. The caller interrupts them all: nobody else asks for that page.
    #[must_use]
    pub fn who_is_behind(&self, moment: Moment) -> (u64, Moment) {
        self.moments.behind(self.moments.with_wanted(moment))
    }

    /// Whether vCPU `cpu` is in translated code and has not been quiet since `moment`.
    #[must_use]
    pub fn is_behind(&self, cpu: usize, moment: Moment) -> bool {
        self.moments.is_behind(cpu, moment)
    }

    /// Gives vCPU `cpu` again what a `TLBI` for a range took from it, as far as its tables still lead there. For a vCPU
    /// that goes to code of EL0, and has just found some.
    pub fn give_back_taken(&self, cpu: usize, walks: &mut dyn Walks) {
        if let Some(runs) = &self.runs {
            runs.give_back(cpu, &mut self.counted(cpu, walks));
        }
    }

    /// The unit and the row that the host address `host` is in, if a unit's code is there. A dropped
    /// unit answers too, until its memory is used again.
    #[must_use]
    pub fn find_host(&self, host: u64) -> Option<(UnitId, Row)> {
        self.inner.lock().placed.find_host(host)
    }

    /// The row at the host address where a vCPU left a unit, with all it takes to tell the ARM CPU's state
    /// there. `None` if no unit's own code is there. The unit may have been dropped. It takes no lock.
    ///
    /// # Safety
    ///
    /// If `host` is in a code area, it is in a unit whose memory is not used again before this returns: this
    /// vCPU was in it and has not been [`Cache::quiet`] since, or nobody else uses the cache.
    #[must_use]
    pub unsafe fn origin(&self, host: u64) -> Option<Origin> {
        // SAFETY: a unit is freed once every vCPU has been quiet since its drop, by whoever uses the cache.
        unsafe { self.left.origin(host) }
    }

    /// Whether the code there is a [region](unit::Unit::is_region)'s: for whoever may not ask for its [origin](Cache::origin).
    ///
    /// # Safety
    ///
    /// That of [`Cache::origin`].
    #[must_use]
    pub unsafe fn is_region(&self, host: u64) -> bool {
        // SAFETY: as in `origin`.
        unsafe { self.left.is_region(host) }
    }

    /// The page now of a row's word of a unit that [`Cache::origin`] once named for a host address, and the ARM address: it may have
    /// gone to another one with all its units. The rest of that answer is as it was, so this is a quicker way to have it again.
    /// `None`: the host address may be another unit's by now.
    ///
    /// # Safety
    ///
    /// What is asked for in [`Cache::origin`] holds now, for the same address.
    #[must_use]
    pub unsafe fn still(&self, unit: UnitId, word: u32) -> Option<(Key, u64)> {
        // SAFETY: as in `origin`.
        unsafe { self.left.still(unit, word) }
    }

    /// Whether [`Cache::still`] has an answer. Each read and write of a device asks this.
    #[must_use]
    pub fn is_still(&self, unit: UnitId) -> bool {
        self.left.generation(unit.slot) == unit.generation
    }

    /// Whether a unit of one page was made from these words of it. `None`: it is gone.
    #[must_use]
    pub fn is_from(&self, unit: UnitId, words: &[u32]) -> Option<bool> {
        let inner = self.inner.lock();
        // Nobody drops it while this has the lock.
        self.is_still(unit)
            .then(|| inner.placed.of(unit.slot).notes().source.is_of(words))
    }

    /// The first byte of the unit's code that has this one.
    ///
    /// # Safety
    ///
    /// What was said for [`Cache::origin`] still holds.
    #[must_use]
    pub unsafe fn front(&self, host: u64) -> Option<u64> {
        // SAFETY: as in `origin`.
        unsafe { self.left.front(host) }
    }

    /// The row behind one, where the code of an instruction ends that does not go elsewhere.
    ///
    /// # Safety
    ///
    /// What was said for [`Cache::origin`] still holds.
    #[must_use]
    pub unsafe fn behind(&self, origin: &Origin) -> Option<Origin> {
        // SAFETY: as in `origin`.
        unsafe { self.left.behind(origin) }
    }

    /// What a unit was made from.
    #[must_use]
    pub fn key(&self, id: UnitId) -> Option<Key> {
        self.inner.lock().placed(id).map(Placed::key)
    }
}

impl Inner {
    fn placed(&self, id: UnitId) -> Option<&Placed> {
        let its = self.placed.generation(id.slot) == id.generation;
        self.placed.get(id.slot).filter(|_| its)
    }

    fn live(&self, id: UnitId) -> Option<&Placed> {
        self.placed(id).filter(|_| self.placed[id.slot].is_live())
    }

    /// Gives a page that has no units those of another address that are of the same frame, if they are asleep and no vCPU
    /// can be in them: a process that ends leaves the code of its program to the next. True if it did.
    /// They stay asleep: whether anybody may have them at all, `find` says.
    fn take_over(&mut self, key: &Key, moments: &Moments) {
        // What ends in front of a breakpoint does so at one address.
        if self.pages.contains_key(key)
            || self.compared.contains(&(key.frame & !(PAGE - 1)))
            || key.ctx.has(Ctx::POINTS)
        {
            return;
        }
        let its = self.pages.range(first_of(key.frame)..);
        let its = its.take_while(|(from, _)| from.frame == key.frame);
        let asleep = its.filter(|(from, page)| from.ctx == key.ctx && page.asleep);
        let mut asleep = asleep.take(LOOKED_AT);
        let mut wanted = None;
        let from = asleep.find(|(_, page)| {
            let is_idle = moments.passed(page.slept);
            if !is_idle {
                // One is enough.
                wanted = Some(wanted.map_or(page.slept, |other: Moment| other.min(page.slept)));
            }
            is_idle
        });
        let Some(from) = from.map(|(from, _)| *from) else {
            if let Some(wanted) = wanted {
                moments.want(wanted);
            }
            return;
        };
        let Some(page) = self.pages.remove(&from) else {
            return;
        };
        let further = key.va_page.wrapping_sub(from.va_page);
        let slots = slots_of(&page.starts);
        // The page has slept for a while, so all of it comes from memory. To wait for one unit after the other took 1.7
        // times as long.
        self.placed.fetch_pcs(&slots);
        let area = &mut self.code[level(key.ctx)].area;
        let mut pcs = Vec::with_capacity(slots.len() * PCS);
        for &slot in &slots {
            let unit = self.placed.of(slot);
            let its = unit.pcs().map(|at| unit.at + at);
            pcs.extend(its.inspect(|&at| area.fetch(at)));
        }
        for at in pcs {
            area.add(at, further);
        }
        for &slot in &slots {
            self.free_gates(level(key.ctx), slot);
            self.move_guesses(key.ctx, slot, further);
            self.placed.give(slot, *key);
        }
        self.fresh.wrote();
        // What it leads to is right only from the same address. With runs it was cut as the page fell asleep.
        for slot in slots {
            if self.runs.is_none() {
                self.cut_own(slot, key);
            }
            debug_assert!(
                !self.leads_out(slot, key),
                "a page that slept leads to another"
            );
        }
        self.by_age[1][level(key.ctx)].insert(page.age, *key);
        self.places.parts.add(key.va_page);
        self.places.parts.take(from.va_page);
        self.records.move_to(page.code, key);
        self.pages.insert(*key, page);
        self.taken_over += 1;
    }

    /// The pages of the same frame as `key`, at other addresses, that nobody has a mark for, nor can be in.
    fn unused(&mut self, key: &Key, moments: &Moments) -> Vec<Key> {
        let Some(names) = &self.runs else {
            return Vec::new();
        };
        let its = self.pages.range(first_of(key.frame)..);
        let its = its.take_while(|(other, _)| other.frame == key.frame);
        let its = its.filter(|(other, _)| other.ctx == key.ctx);
        let mut count = 0;
        let awake = its.filter_map(|(key, page)| Some((*key, page.number?)));
        let is_unused = |(key, number)| {
            let left = names.runs.is_left_since(number)?;
            if moments.passed(left) {
                return Some(key);
            }
            moments.want(left);
            None
        };
        let awake = awake.inspect(|_| count += 1);
        let unused: Vec<Key> = awake.filter_map(is_unused).take(LOOKED_AT).collect();
        self.copies[0] += 1;
        self.copies[1] += count;
        self.copies[2] += unused.len() as u64;
        unused
    }

    /// Whether nobody has a mark for a page that is awake, nor can be in it.
    fn is_unused(&self, key: &Key, moments: &Moments) -> bool {
        let number = self.number(key);
        let names = self.runs.as_ref();
        number
            .is_some_and(|number| names.is_some_and(|names| names.runs.is_unused(number, moments)))
    }

    /// What is known of a page without the lock.
    fn code_at(&self, key: &Key) -> Option<&Code> {
        self.records.code(self.pages.get(key)?.code)
    }

    /// The same for that of a unit, without a search.
    fn record_of(&self, slot: u32) -> Option<&Code> {
        self.records.code(self.placed[slot].page)
    }

    fn number(&self, key: &Key) -> Option<u32> {
        self.pages.get(key)?.number
    }

    /// Notes by which mapping somebody has found a page, who is about to get a mark for it.
    fn found_by(&mut self, key: &Key, by: Mapping) {
        if let Some(page) = self.pages.get_mut(key) {
            self.places.found_by(key, page, by);
        }
    }

    /// See [`Page::wide`].
    fn wide(&self, key: &Key) -> Option<u8> {
        self.pages.get(key)?.wide
    }

    /// Whether a page, or a new one, has the numbers that it needs, or can have them.
    fn has_number(&self, page: Option<(Number, Option<u32>)>) -> bool {
        let has_run = page.is_some_and(|(_, run)| run.is_some());
        (has_run || self.runs.as_ref().is_none_or(Names::has_left))
            && (page.is_some() || self.records.has_left())
    }

    /// Lets addresses lead to a page's units again, if it is asleep.
    fn wake(&mut self, key: &Key) {
        let Some(page) = self.pages.get_mut(key) else {
            return;
        };
        if core::mem::take(&mut page.asleep) {
            let [awake, asleep] = &mut self.by_age;
            let from = core::mem::replace(&mut page.age, self.ages);
            page.used = self.ages;
            asleep[level(key.ctx)].remove(&from);
            awake[level(key.ctx)].insert(self.ages, *key);
            self.ages += 1;
            self.places.list(key, page.wide);
            if self.runs.is_none()
                && let Some(code) = self.records.code(page.code)
            {
                code.set_run(Code::OPEN);
            }
        }
    }

    /// The code of a page's word, whether the page is awake or not.
    fn start(&self, key: &Key, word: u32) -> Option<Found> {
        let (slot, code) = self.entered_at(key, word).next()?;
        Some(Found {
            unit: UnitId {
                slot,
                generation: self.placed.generation(slot),
            },
            pc: key.pc(word),
            host: self.code[level(key.ctx)].area.run(code),
        })
    }

    /// The code itself of an entry, behind its gate.
    fn host_of(&self, level: usize, start: &Start) -> u64 {
        let area = &self.code[level].area;
        area.run(code_of(area, start))
    }

    /// The code of an address in the pages that are awake, of those whose run `may` be the one.
    fn awake(&self, ctx: Ctx, pc: u64, may: impl Fn(Option<u32>) -> bool) -> Option<Found> {
        let mut found = None;
        self.records.with_address(ctx, pc, |_, _, key| {
            let page = self.pages.get(key).filter(|page| !page.asleep);
            if found.is_none() && page.is_some_and(|page| may(page.number)) {
                found = self.start(key, ((pc - key.va_page) / 4) as u32);
            }
        });
        found
    }

    /// Notes a unit that is written, and adds its entries to `starts`, for [`Inner::lead_to`]. `page` is what its page has, if it is
    /// there. Returns the unit, where it is in the area, and the number of its page. `None`, and nothing changes, if it can't have a
    /// place in the lists.
    fn place(
        &mut self,
        (key, page): (Key, Option<(Number, Option<u32>)>),
        ready: Ready<'_>,
        Written { room, gates, front }: Written<'_>,
        starts: &mut Vec<Start>,
    ) -> Option<(UnitId, u32, Number)> {
        let Ready {
            view,
            stubs,
            len,
            notes,
            kept,
            #[cfg(feature = "checks")]
            image,
        } = ready;
        let code_len = view.code.len() as u32;
        let level = level(key.ctx);
        let slot = self.placed.next()?;
        let (is_new, number) = (page.is_none(), page.and_then(|(_, number)| number));
        let record = match page {
            Some((record, _)) => record,
            None => self.records.enter(&key)?.0,
        };
        if let Some(entry) = view.entries().next() {
            self.watch.comes(&key, entry.word, locks::clock());
        }
        let at = room.keep();
        self.fresh.wrote();
        assert!(
            gates.is_none_or(|gates| gates.can_change()),
            "marks are too far from each other"
        );
        self.gates[level] = gates;
        let first = front.filter(|&(run, _)| number == Some(run));
        let first = first.map(|(_, word)| word);
        let id = UnitId {
            slot,
            generation: self.placed.generation(slot),
        };
        self.units += 1;
        self.notes += kept;
        self.count_parts(&notes);
        let state = State {
            front: first.map_or(Front::None, |_| Front::Way),
            first: first.unwrap_or(0),
            ..State::of(record, stubs, Stands::Yes)
        };
        let placed = Placed::new(
            key,
            (at, code_len),
            notes,
            None,
            #[cfg(feature = "checks")]
            image,
        );
        let memory = at / GRAIN * GRAIN;
        self.placed
            .put(slot, memory..memory + len, number, (placed, state));
        if is_new {
            self.places.parts.add(key.va_page);
            // One that needs marks is for nobody yet: `find` lets the first in.
            let asleep = self.runs.is_some();
            let gone = self.made_room.get_mut(key.frame);
            let (used, owed) = gone.map_or((0, 0), |gone| {
                let Gone { used, owed, .. } = gone;
                (core::mem::take(used), core::mem::take(owed))
            });
            if used != 0 {
                let next = self.unused_longest(level..level + 1, LOOKS, |_| false);
                let next = next.and_then(|key| Some(self.pages.get(&key)?.used));
                self.trials[level].comes_back(key, self.ages, used, next);
            }
            let page = Page {
                code: record,
                starts: Starts::NONE,
                age: self.ages,
                came: self.ages,
                used: self.ages,
                asleep,
                slept: Moment::PAST,
                number: None,
                wide: None,
                regions: Vec::new(),
                owed,
            };
            self.ages += 1;
            self.by_age[usize::from(asleep)][level].insert(page.age, key);
            self.notes += PAGE_NOTES;
            if !asleep {
                self.places.list(&key, page.wide);
            }
            self.pages.insert(key, page);
        }
        let entries = Notes::entered(view.notes);
        starts.extend(listed(slot, at, entries, first).inspect(|start| {
            if first.map(u32::from) == Some(start.word()) {
                start.set_way(Err(Gate(at - FRONT_GATE_LEN)));
            }
        }));
        if let Some(word) = first {
            let (pc, gate) = (key.pc(word.into()), at - FRONT_GATE_LEN);
            let host = self.code[level].area.run(gate);
            self.offer(key.ctx, Entry { pc, host });
        }
        Some((id, at, record))
    }

    /// Lets the entries of new units be found, behind what the page has for the same word, which stays the one that is found.
    /// So many units are `new`, which may be back again.
    fn lead_to(&mut self, key: &Key, starts: Vec<Start>, new: u32) {
        let Some(page) = self.pages.get_mut(key).filter(|_| !starts.is_empty()) else {
            return;
        };
        let back = page.owed.min(new);
        page.owed -= back;
        self.back += u64::from(back);
        let before = page.starts.add(starts);
        if let Some(before) = &before {
            self.notes = self.notes + page.starts.bytes() - before.bytes();
        }
        if let Some(code) = self.records.code(page.code) {
            if before.is_some() {
                code.publish(&page.starts);
            }
            if !page.asleep && page.number.is_none() {
                code.set_run(Code::OPEN);
            }
        }
        if let Some(before) = before.filter(|before| !before.is_empty()) {
            self.old_bytes += before.bytes();
            self.replaced.push(Old::Starts(before));
        }
    }

    /// Notes where a vCPU goes. What is only linked beforehand is not noted: it would take the place of what runs.
    fn know(&mut self, to: Found, since: u64) {
        if let Some(key) = self.live(to.unit).map(Placed::key) {
            self.list(&key, to.unit.slot, to.pc);
            self.placed.know(&key, to, since);
        }
    }

    /// Links the exit at a place in a level's area.
    fn link(
        &mut self,
        (level, exit): (usize, u32),
        to: Found,
        came: bool,
        moments: &Moments,
    ) -> bool {
        const LINKED: usize = 0;
        const GONE: usize = 1;
        const ASLEEP: usize = 2;
        const FULL: usize = 3;
        let since = regret::now();
        let Some((slot, from, pc)) = self.exit(level, exit) else {
            return false;
        };
        let Some(target) = self.live(to.unit) else {
            self.linking[GONE] += 1;
            return false;
        };
        let straight = self.may_go_straight((slot, from), (to.unit.slot, target), moments);
        let (from_run, target_run) = (self.placed.run(slot), self.placed.run(to.unit.slot));
        let (from, target) = (from.key(), target.key());
        // One context is one level, so both are in one area.
        let asks = self.asks_at(from.ctx, pc);
        if !self.placed[slot].is_live() || pc != to.pc || from.ctx != target.ctx || asks {
            self.linking[GONE] += 1;
            return false;
        }
        // The page that a vCPU leaves may wake in another run than it is in.
        let sleeps = self
            .record_of(slot)
            .is_none_or(|code| code.run() == Code::ASLEEP);
        if sleeps && target_run.is_some() {
            self.linking[ASLEEP] += 1;
            return false;
        }
        // Nobody goes past its gate, wherever he comes from.
        if self.placed[to.unit.slot].has_region()
            && let Some(region) = self.region_at(&target, pc)
        {
            let is_linked = self.link_to_region(level, exit, region);
            self.linking[if is_linked { LINKED } else { FULL }] += 1;
            return is_linked;
        }
        let to_host = if straight {
            Some(to.host)
        } else {
            self.way_to(&target, to)
        };
        let is_past_gate = to_host == Some(to.host);
        let area = &self.code[level].area;
        let at = displacement_of(area, exit);
        let run = area.run(at);
        let Some(distance) = to_host.and_then(|to| displacement(run, to)) else {
            self.linking[FULL] += 1;
            return false;
        };
        self.add_link(level, exit, to.unit.slot, is_past_gate, came);
        self.code[level].area.store(at, distance);
        if !straight && from_run == target_run {
            // For [`Inner::straighten`]. Most pages that come to a run have none of these.
            for (slot, key) in [(slot, from), (to.unit.slot, target)] {
                if let Some(code) = self.record_of(slot)
                    && let came = code.came()
                    && !moments.passed(came)
                    && !code.set_bent(true)
                {
                    self.retired.push_back((came, Retired::Came(key)));
                }
            }
        }
        self.linking[LINKED] += 1;
        self.tell_made(level, exit, since);
        true
    }

    /// Links the exits of a page's unit to what they lead to, if that is there and whoever may be in the unit may be there:
    /// in its page, or in another of its run.
    fn link_own(&mut self, key: &Key, slot: u32, moments: &Moments) {
        let Some(run) = self
            .placed
            .get(slot)
            .filter(|unit| unit.key() == *key)
            .map(|_| self.placed.run(slot))
        else {
            return;
        };
        if !self.placed[slot].is_live() {
            return;
        }
        let level = level(key.ctx);
        for exit in self.exits_of(slot) {
            if self.link_of(level, exit).is_some() {
                continue;
            }
            let Some((_, _, pc)) = self.exit(level, exit) else {
                continue;
            };
            let inside = pc.wrapping_sub(key.va_page);
            let to = if inside < PAGE {
                self.start(key, inside as u32 / 4)
            } else {
                self.awake(key.ctx, pc, |its| its == run)
            };
            if let Some(to) = to {
                self.link((level, exit), to, false, moments);
            }
        }
    }

    /// Whether whoever may be in a unit may enter another without asking. One of its page: yes. One of its run: once nobody
    /// is in the run who has not found that page, nor in the first page who has not found the run.
    fn may_go_straight(
        &self,
        (from_slot, from): (u32, &Placed),
        (to_slot, to): (u32, &Placed),
        moments: &Moments,
    ) -> bool {
        let to_run = self.placed.run(to_slot);
        let has_come = |slot| {
            let code = self.record_of(slot);
            code.is_some_and(|code| moments.passed(code.came()))
        };
        to_run.is_none()
            || from.key() == to.key()
            || self.placed.run(from_slot) == to_run && has_come(from_slot) && has_come(to_slot)
    }

    /// Has the links from a page to others of its run go there straight, if they may, and if `all` those to it as well: so many are looked
    /// at, which go off. False if there are more, and the next call goes on with them. If the page gets or loses units meanwhile it
    /// may miss some, and they keep their gates.
    fn straighten(&mut self, key: &Key, all: bool, left: &mut usize, moments: &Moments) -> bool {
        let before = self.straightened.take();
        let Some(page) = self.pages.get(key).filter(|page| !page.asleep) else {
            return true;
        };
        if let Some(code) = self.records.code(page.code) {
            // It has slept since. Then it is noted once more, if there is anything to do.
            if !moments.passed(code.came()) {
                return true;
            }
            // What gets a gate from here on is noted anew.
            if all && before.is_none() {
                code.set_bent(false);
            }
        }
        let level = level(key.ctx);
        // In order, so that those behind the one that was looked at last are the rest, also if some have gone or come.
        let slots = slots_of(&page.starts);
        let behind = |last: u32| slots.partition_point(|&slot| slot < last);
        let (mut slot_of_link, mut next) = (all.then_some(0), None);
        let (mut slot_of_exit, mut looked) = (0, 0);
        match before {
            Some(Straightened::To { slot, link }) => {
                (slot_of_link, next) = (Some(slot), Some(link))
            }
            Some(Straightened::From { slot, exits }) => {
                (slot_of_link, slot_of_exit, looked) = (None, slot, exits);
            }
            None => {}
        }
        for &slot in slot_of_link.map_or(&[][..], |first| &slots[behind(first)..]) {
            let first = next.take().filter(|_| slot_of_link == Some(slot));
            let mut link = first.unwrap_or_else(|| self.linked_to(slot)[0]);
            while link != NONE {
                if *left == 0 {
                    self.straightened = Some(Straightened::To { slot, link });
                    return false;
                }
                *left -= 1;
                let Link { exit, after, .. } = *self.links.get(link);
                // One that turns is in another list from then on, and no other one is.
                self.go_straight(level, exit, moments);
                link = after;
            }
        }
        for &slot in &slots[behind(slot_of_exit)..] {
            let first = core::mem::take(&mut looked);
            let first = if slot == slot_of_exit { first } else { 0 };
            for (exits, exit) in self.exits_of(slot).enumerate().skip(first) {
                if *left == 0 {
                    self.straightened = Some(Straightened::From { slot, exits });
                    return false;
                }
                *left -= 1;
                self.go_straight(level, exit, moments);
            }
        }
        true
    }

    /// Whether the exit is linked past the gate now.
    fn go_straight(&mut self, level: usize, exit: u32, moments: &Moments) -> bool {
        let Some(slot) = self.link_of(level, exit).map(Link::to) else {
            return false;
        };
        let Some((from_slot, from, pc)) = self.exit(level, exit) else {
            return false;
        };
        let to = self.placed.of(slot);
        if !self.may_go_straight((from_slot, from), (slot, to), moments) {
            return false;
        }
        let host = self.host_at(slot, pc);
        host.is_some_and(|host| self.turn_link(level, exit, host, true))
    }

    fn table(&mut self, ctx: Ctx) -> Lookups {
        /// So many bytes are made at once.
        const PART: u32 = 32 << 10;
        self.asked += 1;
        let (level, len, asked) = (level(ctx), self.table_len, self.asked);
        let known = self.lookups.iter_mut().find(|lookup| lookup.ctx == ctx);
        let at = if let Some(lookup) = known {
            lookup.asked = asked;
            lookup.at
        } else {
            let all = len + self.second_of(level);
            let tables = &mut self.tables[level];
            // Nobody has its context yet: it is for whoever asks as the last of it is made.
            let begun = self.making[level].take();
            let begun = begun.or_else(|| Some((tables.space.take(all, None)?.keep(), 0)));
            let Some((at, from)) = begun else {
                return Lookups::Full;
            };
            let to = all.min(from + PART);
            tables.area.empty_entries(at, from.min(len)..to.min(len));
            let second = |to: u32| to.saturating_sub(len);
            tables
                .area
                .empty_entries(at + len, second(from)..second(to));
            if to < all {
                self.making[level] = Some((at, to));
                return Lookups::Unfinished;
            }
            self.lookups.push(Lookup { ctx, at, asked });
            at
        };
        let area = &self.tables[level].area;
        let mask = |len: u32| u64::from(len.saturating_sub(size_of::<Entry>() as u32));
        let second_len = self.second_of(level);
        let second = if second_len == 0 { at } else { at + len };
        Lookups::There(Table {
            at: area.run(at),
            mask: mask(len),
            second: area.run(second),
            second_mask: mask(second_len),
            ctx,
        })
    }

    /// Bytes of the second table behind each lookup table of a level.
    const fn second_of(&self, level: usize) -> u32 {
        if level == 0 { self.second_len } else { 0 }
    }

    /// Where the entry of `pc` is in the second table of a context whose first is at `at`, in the area.
    fn second_place(&self, (level, at): (usize, u32), pc: u64) -> Option<u32> {
        let mask = self
            .second_of(level)
            .checked_sub(size_of::<Entry>() as u32)?;
        Some(at + self.table_len + second_offset(pc, mask.into()) as u32)
    }

    /// Has code find a new unit by the gate in front of it, if there is room for that in the second table.
    fn offer(&mut self, ctx: Ctx, entry: Entry) {
        if self.asks_at(ctx, entry.pc) {
            return;
        }
        let level = level(ctx);
        let mut lookups = self.lookups.iter();
        let of_ctx = lookups.find(|lookup| lookup.ctx == ctx);
        let at = of_ctx.and_then(|lookup| self.second_place((level, lookup.at), entry.pc));
        let area = &mut self.tables[level].area;
        if let Some(at) = at.filter(|&at| area.entry(at).host == 0) {
            area.store_entry(at, entry);
        }
    }

    /// Takes the lookup table of a level out of use that was asked for longest ago.
    fn take_oldest_table(&mut self, level: usize) -> Option<Lookup> {
        let lookups = self.lookups.iter().enumerate();
        let its = lookups.filter(|(_, lookup)| self::level(lookup.ctx) == level);
        let (oldest, _) = its.min_by_key(|(_, lookup)| lookup.asked)?;
        Some(self.lookups.swap_remove(oldest))
    }

    /// Where a unit's memory begins, and how long it is: a gate, its code and stubs, and where vCPUs have marks the end of the gate.
    fn memory_of(&self, slot: u32) -> (u32, u32) {
        self.placed.memory_of(slot, self.runs.is_some())
    }

    /// The bytes that everything kept about units takes from the allocator.
    fn noted(&self) -> usize {
        let runs = self.runs.as_ref().map_or(0, Names::bytes) + self.notes_of_gone();
        let kept = self.links.bytes() + self.sites.bytes();
        let records = kept + self.placed.bytes() + runs;
        let old = self.old.bytes() + self.old_bytes + self.records.bytes();
        let parts = self.places.parts.bytes();
        self.notes
            + self.retired.bytes()
            + old
            + records
            + parts
            + self.free_notes()
            + self.watch.bytes()
    }

    /// Those of them that say which pages made room, and which came back.
    fn notes_of_gone(&self) -> usize {
        let tried = self.trials.iter().map(Trial::bytes).sum::<usize>();
        tried + self.made_room.len() * GONE_NOTES
    }

    /// Those of them that say which code is free.
    fn free_notes(&self) -> usize {
        self.code.iter().map(|code| code.space.notes()).sum()
    }

    /// Those of them that come free once every vCPU has been quiet.
    fn waiting(&self) -> usize {
        self.unfreed_notes + self.retired.bytes() + self.old_bytes
    }

    /// Counts what the parts of a new unit's notes take, if anybody wants to know.
    fn count_parts(&mut self, notes: &[u8]) {
        if regret::ON {
            let its = Notes::parts(notes);
            self.parts
                .iter_mut()
                .zip(its)
                .for_each(|(all, its)| *all += its);
        }
    }

    /// How many bytes there may be, of notes or of a level's code.
    fn most(&self, what: Why, level: usize) -> usize {
        match what {
            Why::Code => self.code[level].area.len() as usize,
            _ => self.most_notes,
        }
    }

    /// The bytes of notes, or of a level's code, that no drop has let go of.
    fn stays(&self, what: Why, level: usize) -> usize {
        match what {
            Why::Code => self.code[level].taken() as usize - self.unfreed[level] as usize,
            _ => self.noted() - self.waiting(),
        }
    }

    /// How many more pages of these levels are to sleep. The less room there is for `what`, the more, so that they don't all fall asleep
    /// at once: none while an eighth is left, and an eighth of the pages when nothing is.
    fn too_few_sleep(&self, what: Why, levels: core::ops::Range<usize>) -> usize {
        let most = self.most(what, levels.start);
        let last = (most / LAST).max(1);
        let filled = self.stays(what, levels.start).saturating_sub(most - last);
        if filled == 0 {
            return 0;
        }
        let [awake, asleep] = [0, 1].map(|asleep| {
            let by_age = &self.by_age[asleep][levels.clone()];
            by_age.iter().map(BTreeMap::len).sum::<usize>()
        });
        let wanted = (awake + asleep) / LAST * filled / last;
        wanted.saturating_sub(asleep)
    }

    /// Notes that a program writes code to these 16 KiB.
    fn note_written(&mut self, frame: u64) {
        if self.written.contains_key(&frame) {
            return;
        }
        if self.written.len() >= self.most_remembered() {
            self.written.remove_next();
        }
        self.written.get_or_insert_with(frame, || ());
    }

    fn most_remembered(&self) -> usize {
        REMEMBERED.min(self.most_notes / 16 / GONE_NOTES)
    }

    /// The page to make room first, of these levels: one [on trial](trial), the one that has been asleep for longest, or if none is,
    /// awake.
    fn oldest(
        &mut self,
        levels: core::ops::Range<usize>,
        looks: usize,
        is_run: impl Fn(u32) -> bool,
    ) -> Option<Key> {
        let came = |key: &Key| Some(self.pages.get(key)?.came);
        for level in levels.clone() {
            let its = [0, 1].map(|asleep| self.by_age[asleep][level].len());
            let count = its.into_iter().sum();
            let tried = self.trials[level].next(count, self.ages, came);
            if tried.is_some() {
                return tried;
            }
        }
        self.unused_longest(levels, looks, is_run)
    }

    /// The same without those on trial. `None`: of so many that are awake somebody has come to each.
    fn unused_longest(
        &mut self,
        levels: core::ops::Range<usize>,
        looks: usize,
        is_run: impl Fn(u32) -> bool,
    ) -> Option<Key> {
        let asleep = first(&self.by_age[1][levels.clone()]).map(|(_, key)| key);
        asleep.or_else(|| self.awake_longest(levels, looks, is_run))
    }

    /// The page of these levels that has been awake for longest since anybody came to it, and whose number `is_run` doesn't say that
    /// somebody runs it. `None` if it is not among so many.
    fn awake_longest(
        &mut self,
        levels: core::ops::Range<usize>,
        looks: usize,
        is_run: impl Fn(u32) -> bool,
    ) -> Option<Key> {
        for _ in 0..looks {
            let (age, key) = first(&self.by_age[0][levels.clone()])?;
            let page = self.pages.get_mut(&key)?;
            let was_used = self.records.code(page.code).is_some_and(Code::was_used);
            if !was_used && !page.number.is_some_and(&is_run) {
                return Some(key);
            }
            // Somebody has come to it since, so others go before it.
            let by_age = &mut self.by_age[0][level(key.ctx)];
            by_age.remove(&age);
            (page.age, page.used) = (self.ages, self.ages);
            by_age.insert(page.age, key);
            self.ages += 1;
        }
        None
    }

    /// Keeps the digest of a page whose units are about to go, though its words stay, and when it was used.
    fn remember(&mut self, key: &Key) {
        let digest = self.code_at(key).and_then(Code::digest);
        let used = self.pages.get(key).map_or(0, |page| page.used);
        let (now, most) = (self.made_room.len(), self.most_remembered());
        regret::filled(regret::Bound::Digests, now as u64, most as u64);
        if now >= most
            && let Some(gone) = self.made_room.remove_next()
        {
            regret::thrown(regret::Bound::Digests, regret::hash(&[gone]));
        }
        let gone = Gone {
            digest,
            used: 0,
            owed: 0,
        };
        let gone = self.made_room.get_or_insert_with(key.frame, || gone);
        // The words are the same as long as this is here.
        gone.digest = digest.or(gone.digest);
        gone.used = used;
    }

    /// Notes that a page has lost units for room, and lacked some already.
    fn owe(&mut self, key: &Key, units: u32, before: u32) {
        if let Some(page) = self.pages.get_mut(key) {
            page.owed += units;
        } else if let Some(gone) = self.made_room.get_mut(key.frame) {
            gone.owed += units + before;
        }
    }

    /// Whether anything is made from a frame.
    fn has_page(&self, frame: u64) -> bool {
        let page = self.pages.range(first_of(frame)..).next();
        page.is_some_and(|(key, _)| key.frame == frame)
    }

    /// Forgets the digests that the frames' pages left behind, and which of their words met tags, if no unit is there whose words
    /// will be compared.
    fn forget(&mut self, frames: &RangeInclusive<u64>) {
        while let Some((&frame, _)) = self.made_room.range(frames.clone()).next() {
            self.made_room.remove(frame);
        }
        // One after the other, as nobody could refuse the memory for a list of them: a range may have all frames there are.
        let (first, last) = (
            Bound::Included(*frames.start()),
            Bound::Included(*frames.end()),
        );
        let mut from = first;
        while let Some((&frame, _)) = self.tagged.range((from, last)).next() {
            if !self.has_page(frame) {
                self.tagged.remove(frame);
            }
            from = Bound::Excluded(frame);
        }
        let mut from = first;
        while let Some((&frame, _)) = self.splits.range((from, last)).next() {
            if !self.has_page(frame) {
                self.splits.remove(frame);
            }
            from = Bound::Excluded(frame);
        }
    }

    /// Where the code is for who comes from elsewhere: the gate of a region that is entered there, or as [`Inner::way_to`] says.
    fn best_way_to(&mut self, key: &Key, to: Found) -> Option<u64> {
        let has_region = self.placed[to.unit.slot].has_region();
        let region = has_region.then(|| self.region_at(key, to.pc)).flatten();
        if let Some(region) = region {
            self.list(key, to.unit.slot, to.pc);
            return Some(self.way_to_region(region));
        }
        self.way_to(key, to)
    }

    /// Where the code of a unit is for who comes from elsewhere: that itself, or where vCPUs have marks the gate in front of it, which
    /// the first to come has made: of a unit's first entry right there, of the others in a [`Block`]. `None`: there is no room.
    fn way_to(&mut self, key: &Key, to: Found) -> Option<u64> {
        let unit = self.placed.of(to.unit.slot);
        let Some(number) = self.placed.run(to.unit.slot) else {
            self.list(key, to.unit.slot, to.pc);
            return Some(to.host);
        };
        let (level, at) = (level(key.ctx), unit.at);
        // Nearly always. The page's entries are not to be searched for it.
        let word = (to.pc.wrapping_sub(key.va_page) / 4) as u32;
        if self.placed[to.unit.slot].is_way_to(word) {
            return Some(self.code[level].area.run(at - FRONT_GATE_LEN));
        }
        self.list(key, to.unit.slot, to.pc);
        let starts = &self.pages.get(key)?.starts;
        let mut of_word = starts.entries().of(word);
        let start = of_word.find(|start| start.slot == to.unit.slot)?;
        let Pool { area, space } = &mut self.code[level];
        if let Err(Gate(gate)) = start.way() {
            return Some(area.run(gate));
        }
        let gates = self.gates[level]?;
        let len = self.placed.memory_of(start.slot, true).1;
        let unit = &mut self.placed[start.slot];
        if start.way() == Ok(at) && unit.front == Front::None {
            let shut = at - FRONT + len - SHUT_LEN;
            let number = gates.marks + number;
            let (front, end) = front_gate(to.host, number, to.pc, area.run(shut), gates.walk);
            // Others may be in the unit, but nobody has come here yet.
            area.copy(shut, &end);
            area.copy(at - FRONT_GATE_LEN, &front);
            self.fresh.wrote();
            (unit.front, unit.first) = (Front::Way, word as u16);
            start.set_way(Err(Gate(at - FRONT_GATE_LEN)));
            return Some(area.run(at - FRONT_GATE_LEN));
        }
        let last = unit.gates;
        let (before, n) = match last {
            NONE => (NONE, Block::GATES),
            block => Block::read(area, block),
        };
        let (block, before, n) = if n == Block::GATES {
            let block = space.take_small(Block::LEN)?.keep();
            self.placed
                .lend(level, block..block + Block::LEN, start.slot);
            self.placed[start.slot].gates = block;
            (block, last, 0)
        } else {
            (last, before, n)
        };
        let at = Block::gate(block, n);
        let code = gate_to(
            area.run(at),
            to.host,
            gates.marks + number,
            to.pc,
            gates.walk,
        );
        // Nothing leads there yet.
        area.copy(at, &code);
        self.fresh.wrote();
        area.store(block + Block::HEAD, Block::head(before, n + 1));
        start.set_way(Err(Gate(at)));
        Some(area.run(at))
    }

    /// The blocks of a unit's gates.
    fn blocks(&self, level: usize, slot: u32) -> impl Iterator<Item = u32> {
        let area = &self.code[level].area;
        let some = |block: u32| (block != NONE).then_some(block);
        let last = some(self.placed[slot].gates);
        core::iter::successors(last, move |&block| some(Block::read(area, block).0))
    }

    /// Writes a jump into a table. It was asked for at `since`, by [`regret::now`].
    fn enter(&mut self, table: Table, to: Found, since: u64) -> bool {
        let Some(key) = self.live(to.unit).map(Placed::key) else {
            return false;
        };
        if key.ctx != table.ctx || self.asks_at(key.ctx, to.pc) {
            return false;
        }
        let level = level(table.ctx);
        // One that went is another's by now, or its context has got another.
        let mut lookups = self.lookups.iter();
        let Some(&Lookup { at, .. }) = lookups.find(|lookup| lookup.ctx == table.ctx) else {
            return false;
        };
        if self.tables[level].area.run(at) != table.at {
            return false;
        }
        // This has it in the page's list, which cuts what is known.
        let host = self.best_way_to(&key, to);
        self.placed.know(&key, to, since);
        let Some(host) = host else {
            return false;
        };
        let entry = Entry { pc: to.pc, host };
        let second = self.second_place((level, at), to.pc);
        let area = &mut self.tables[level].area;
        let first = at + entry_offset(to.pc, table.mask);
        let last = area.entry(second.unwrap_or(first));
        area.store_entry(first, entry);
        if let Some(second) = second {
            area.store_entry(second, entry);
        }
        if regret::ON {
            let name = |pc| regret::hash(&[table.ctx.0.into(), pc]);
            if last.host != 0 && last.pc != to.pc {
                regret::thrown(regret::Bound::Jumps, name(last.pc));
            }
            regret::needed(regret::Bound::Jumps, name(to.pc)).took(since);
        }
        true
    }

    /// Makes the units of a key, or those in some slots, in order, impossible to reach: the links to them, then their
    /// table entries, then themselves. Their memory stays as it is. Returns the slot of the first, or
    /// [`NONE`], and how many there are.
    ///
    /// All regions of the page go too, or if the words are as they were and other units stay, those that are entered where one of these is.
    fn cut(
        &mut self,
        key: &Key,
        only: Option<&[u32]>,
        is_split: bool,
        went: Option<Went>,
        moments: &Moments,
    ) -> (u32, usize, Option<u32>) {
        let some = only.filter(|slots| self.has_others(key, slots));
        match some {
            Some(slots) if is_split => slots
                .iter()
                .for_each(|&slot| self.cut_regions_at(key, slot)),
            _ => self.cut_regions(key),
        }
        // Nearly always the whole page goes, and then nothing is copied. It goes as well if there is no memory for the list of the others:
        // they are made again, and nobody can do without what this gives back.
        let lists = some.and_then(|slots| self.pages.get(key)?.starts.without(slots));
        if some.is_some() && lists.is_none() {
            self.cut_regions(key);
        }
        let level = level(key.ctx);
        let Some(page) = self.pages.get_mut(key) else {
            return (NONE, 0, None);
        };
        let mut number = None;
        let goes = lists.is_none();
        let (left, some) = lists.unwrap_or_default();
        let before = core::mem::replace(&mut page.starts, left);
        if let Some(code) = self.records.code(page.code) {
            if goes {
                code.set_run(Code::ASLEEP);
                code.go();
            }
            code.publish(&page.starts);
        }
        self.notes = self.notes + page.starts.bytes() - before.bytes();
        let cut = if goes { &before[..] } else { &some };
        if goes {
            self.replaced.push(Old::Page(page.code));
            self.by_age[usize::from(page.asleep)][level].remove(&page.age);
            number = page.number;
            self.notes -= PAGE_NOTES;
            self.places.unlist(key, page.wide);
            self.pages.remove(key);
            self.places.parts.take(key.va_page);
            if self.changed.contains_key(&key.frame) && !self.has_page(key.frame) {
                self.changed.remove(key.frame);
            }
        }
        let slots = slots_of(cut);
        let mut first = NONE;
        let now = locks::clock();
        for &slot in slots.iter().rev() {
            if let Some(went) = went
                && let Some(entry) = self.placed.of(slot).entries().all().next()
            {
                self.watch.goes(key, entry.word, went, now);
            }
            self.cut_links(level, slot, None);
            self.placed[slot].go(core::mem::replace(&mut first, slot));
            let (len, notes) = (self.memory_of(slot).1, self.placed.of(slot).kept());
            let gates = self.blocks(level, slot).count() as u32 * Block::LEN;
            let guesses = self.guess_bytes(slot);
            self.unfreed[level] += len.next_multiple_of(GRAIN) + gates + guesses;
            self.unfreed_notes += notes;
            for exit in self.exits_of(slot) {
                self.tell_cut(level, exit, regret::Bound::LinkGone);
                self.unlink(level, exit);
            }
        }
        self.clear_entries(key, cut);
        let gone = number.and_then(|number| self.leave(number, key, cut, moments));
        self.old_bytes += before.bytes();
        self.replaced.push(Old::Starts(before));
        (first, slots.len(), gone)
    }

    /// Makes the units of a page impossible to reach, but for whoever finds them again by a walk. False,
    /// and nothing changes, if that can't be.
    fn sleep(&mut self, key: &Key) -> bool {
        self.cut_regions(key);
        let Some(page) = self.pages.get_mut(key) else {
            return false;
        };
        let (code, starts) = (page.code, core::mem::take(&mut page.starts));
        let slots = slots_of(&starts);
        let can = slots
            .iter()
            .all(|&slot| self.placed.generation(slot) != u32::MAX);
        if can {
            // As in `take_over`: nobody has used the page for a while.
            self.fetch_exits(level(key.ctx), &slots);
            // First, as whoever finds a unit takes the generation it has as long as it is there.
            if let Some(code) = self.records.code(code) {
                code.set_run(Code::ASLEEP);
                // No link from or to another page stays.
                code.set_bent(false);
            }
            self.clear_entries(key, &starts);
            for slot in slots {
                self.cut_links(level(key.ctx), slot, Some(key));
                if self.runs.is_some() {
                    // It may wake in another run than what it leads to.
                    self.cut_own(slot, key);
                }
                // What was found by an older walk is not to be linked or entered any more.
                self.placed.renew(slot);
            }
        }
        let area = &self.code[level(key.ctx)].area;
        let Some(page) = self.pages.get_mut(key) else {
            return false;
        };
        (page.starts, page.asleep) = (starts, can);
        if can {
            page.number = None;
            without_gates(area, &page.starts, &mut self.placed);
            // Nothing leads there now, but the links of the page's own units, straight. Else a page would have ever more of them.
            if let Some(short) = page.starts.short() {
                if let Some(code) = self.records.code(page.code) {
                    code.publish(&short);
                }
                self.notes = self.notes + short.bytes() - page.starts.bytes();
                let before = core::mem::replace(&mut page.starts, short);
                self.old_bytes += before.bytes();
                self.replaced.push(Old::Starts(before));
            }
        }
        if can {
            let [awake, asleep] = &mut self.by_age;
            let from = core::mem::replace(&mut page.age, self.ages);
            // A vCPU that has the page's mark asks nobody, so until now somebody may have used it.
            page.used = self.ages;
            awake[level(key.ctx)].remove(&from);
            asleep[level(key.ctx)].insert(self.ages, *key);
            self.ages += 1;
            // By no mapping has anybody found it from now on.
            self.places.unlist(key, page.wide.take());
        }
        can
    }

    /// Takes a page's units out of what vCPUs know, and out of the lookup table of its context.
    fn clear_entries(&mut self, key: &Key, starts: &[Start]) {
        let level = level(key.ctx);
        for start in starts {
            let host = self.host_of(level, start);
            self.placed.forget(key.ctx, key.pc(start.word()), host);
        }
        // No table has a unit of a page with a number but by its gate.
        let is_gated = self.runs.is_some();
        let ways = starts
            .iter()
            .filter(|start| !is_gated || start.way().is_err());
        let host = |start: &Start| start.way().unwrap_or_else(|Gate(gate)| gate);
        let mask = u64::from(self.table_len - size_of::<Entry>() as u32);
        let mut lookups = self.lookups.iter();
        let Some(table) = lookups.find(|lookup| lookup.ctx == key.ctx) else {
            return;
        };
        let table = table.at;
        for start in ways {
            let pc = key.pc(start.word());
            let offset = entry_offset(pc, mask);
            let host = self.code[level].area.run(host(start));
            let second = self.second_place((level, table), pc);
            let area = &mut self.tables[level].area;
            area.clear_entry(table + offset, host, Entry::empty(offset));
            if let Some(second) = second {
                let offset = second - table - self.table_len;
                area.clear_entry(second, host, Entry::empty(offset));
            }
        }
    }

    /// When the last unit that `dropped` is for was cut, of those that a vCPU may still be in.
    fn last_retired(&self, dropped: &Dropped, moments: &Moments) -> Moment {
        let oldest = moments.oldest();
        for (moment, retired) in self.retired.iter().rev() {
            match retired {
                // Of an earlier moment than what is before it, maybe.
                Retired::Came(_) | Retired::Parted(_) => {}
                // Nor in what was cut before that.
                _ if *moment <= oldest => break,
                Retired::Units(key, _, wide) if dropped.hits(key, *wide) => return *moment,
                Retired::Units(..) | Retired::Table { .. } | Retired::Number(_) => {}
            }
        }
        Moment::PAST
    }

    /// Frees what was dropped first, or a part of that: no more things than `left`, which go off. No vCPU can be in it. False if there is
    /// more of it, for the next call.
    fn reclaim_first(&mut self, left: &mut usize, moments: &Moments) -> bool {
        let first = self.retired.front().map(|(_, first)| first);
        let mut dropped = match first {
            Some(Retired::Units(_, first, _)) => *first,
            Some(Retired::Came(key) | Retired::Parted(key)) => {
                let (key, all) = (*key, matches!(first, Some(Retired::Came(_))));
                if !self.straighten(&key, all, left, moments) {
                    return false;
                }
                NONE
            }
            _ => NONE,
        };
        while dropped != NONE {
            if *left == 0 {
                if let Some((_, Retired::Units(_, first, _))) = self.retired.front_mut() {
                    *first = dropped;
                }
                return false;
            }
            *left -= 1;
            let slot = dropped;
            dropped = self.placed[slot].next();
            let Some(ctx) = self.placed.get(slot).map(|unit| unit.ctx) else {
                continue;
            };
            let (memory, len) = self.memory_of(slot);
            let guesses = self.free_sites_of(slot);
            let gates: Vec<u32> = self.blocks(level(ctx), slot).collect();
            let Some(unit) = self.placed.take(slot) else {
                continue;
            };
            self.stops.forget(slot);
            let level = level(unit.ctx);
            self.unfreed[level] -= guesses;
            for block in gates {
                self.code[level].space.give(block, Block::LEN);
                self.unfreed[level] -= Block::LEN;
            }
            self.code[level].space.give(memory, len);
            self.unfreed[level] -= len.next_multiple_of(GRAIN);
            self.units -= 1;
            self.notes -= unit.kept();
            self.unfreed_notes -= unit.kept();
            if regret::ON {
                let parts = Notes::parts(&unit.notes);
                self.parts
                    .iter_mut()
                    .zip(parts)
                    .for_each(|(all, its)| *all -= its);
            }
        }
        *left = left.saturating_sub(1);
        match self.retired.pop_front() {
            Some((_, Retired::Table { level, at, len })) => {
                self.tables[level].space.give(at, len);
            }
            Some((_, Retired::Number(number))) => {
                if let Some(runs) = &mut self.runs {
                    runs.give_back(number);
                }
            }
            Some((_, Retired::Units(key, ..))) => self.places.parts.take(key.va_page),
            Some((_, Retired::Came(_) | Retired::Parted(_))) | None => {}
        }
        true
    }
}

/// What placing a unit takes, as far as it is known before the lock is taken.
struct Ready<'a> {
    view: View<'a>,
    /// How many exits it has, and how many sites.
    stubs: [u16; 2],
    /// The bytes of its code with the stubs of these, and room for a gate in front of it.
    len: u32,
    /// What is kept about it.
    notes: Box<[u8]>,
    /// The bytes of the allocations that stay.
    kept: usize,
    #[cfg(feature = "checks")]
    image: &'a Image,
}

/// A unit whose code is in the area, where nobody knows of it yet.
struct Written<'a> {
    room: Room<'a>,
    /// Where vCPUs have marks.
    gates: Option<Gates>,
    /// There is a gate in front of it for this run, and the entry at this word.
    front: Option<(u32, u16)>,
}

impl<'a> Ready<'a> {
    /// Of each exit: where its displacement is in the unit, where its stub is, and the word it goes to.
    fn exits(&self) -> impl Iterator<Item = (u32, u32, i32)> + use<'a> {
        let stubs = (self.view.code.len() as u32..).step_by(EXIT_LEN as usize);
        let exits = self.view.exits().zip(stubs);
        exits.map(|(exit, stub)| (exit.host + 1, stub, exit.word))
    }

    /// Of each site: where its displacement is in the unit, where its stub is, behind those of the exits, and where its lookup is.
    fn sites(&self) -> impl Iterator<Item = (u32, u32, i32)> + use<'a> {
        let first = self.view.code.len() as u32 + self.view.exits().len() as u32 * EXIT_LEN;
        let stubs = (first..).step_by(EXIT_LEN as usize);
        let sites = self.view.sites().zip(stubs);
        sites.map(|((at, lookup), stub)| (at, stub, lookup.cast_signed()))
    }

    /// `None` if it is too long.
    fn new(image: &'a Image, has_gates: bool) -> Option<Ready<'a>> {
        Ready::beside(image, FRONT + if has_gates { SHUT_LEN } else { 0 })
    }

    /// The same for a region.
    fn region(image: &'a Image) -> Option<Ready<'a>> {
        let ready = Ready::beside(image, REGION_FRONT)?;
        Some(Ready {
            kept: ready.kept + Region::KEPT,
            ..ready
        })
    }

    /// With so many bytes for a gate.
    fn beside(image: &'a Image, gate: u32) -> Option<Ready<'a>> {
        let view = image.view();
        let stubs = [view.exits().len(), view.sites().count()];
        let [Ok(exits), Ok(sites)] = stubs.map(u16::try_from) else {
            return None;
        };
        let stubs = u32::from(exits) + u32::from(sites);
        let code = u32::try_from(view.code.len()).ok()?;
        let notes = placed::to_keep(view.notes);
        Some(Ready {
            len: gate
                .checked_add(code)?
                .checked_add(stubs.checked_mul(EXIT_LEN)?)?,
            stubs: [exits, sites],
            kept: placed::kept(&notes) + image.kept_to_compare(),
            view,
            notes,
            #[cfg(feature = "checks")]
            image,
        })
    }
}

/// The page that came first to any of these, and when.
fn first(by_age: &[BTreeMap<u64, Key>]) -> Option<(u64, Key)> {
    let firsts = by_age.iter().filter_map(BTreeMap::first_key_value);
    let (age, key) = firsts.min_by_key(|&(age, _)| age)?;
    Some((*age, *key))
}

/// Where the code of an entry is, behind its gate.
fn code_of(area: &Area, start: &Start) -> u32 {
    let gate = |Gate(gate)| behind_gate(gate, |at| area.load(at));
    start.way().unwrap_or_else(gate)
}

/// Has entries lead to their code, for whom the gates that there are will not do.
fn without_gates(area: &Area, starts: &[Start], units: &mut Units) {
    for start in starts {
        start.set_way(Ok(code_of(area, start)));
        let front = &mut units[start.slot].front;
        if *front == Front::Way {
            *front = Front::Old;
        }
    }
}

/// The slots of the units that are entered there.
fn slots_of(starts: &[Start]) -> Vec<u32> {
    // A unit has many of them, and the list would be as long as theirs if it had each at first.
    let mut slots = Vec::new();
    for start in starts {
        if let Err(at) = slots.binary_search(&start.slot) {
            slots.insert(at, start.slot);
        }
    }
    slots
}

/// The addresses of the mappings of `1 << bits` bytes that have one of `va`.
fn around(va: &RangeInclusive<u64>, bits: u8) -> RangeInclusive<u64> {
    let within = u64::MAX >> (u64::BITS - u32::from(bits));
    va.start() & !within..=va.end() | within
}

/// The first key there can be of a frame.
fn first_of(frame: u64) -> Key {
    Key {
        frame,
        va_page: 0,
        ctx: Ctx(0),
    }
}

/// Where the entry of `pc` is in a table with `mask`, in bytes.
fn entry_offset(pc: u64, mask: u64) -> u32 {
    (pc << 2 & mask) as u32
}
