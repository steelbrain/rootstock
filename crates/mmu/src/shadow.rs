//! One vCPU's x86 page tables, and how all vCPUs learn that an ARM mapping is gone.
//!
//! Each vCPU has tables of its own, a set for each ARM address space it has run lately, with the
//! high half shared by its sets. They are filled when a page is touched and hold nothing that a walk
//! of ARM's tables would not give again, so any part may be thrown away at any time.
//!
//! What keeps a stale mapping from being used:
//!
//! 1. **Only the vCPU itself writes its tables**, inside the monitor with interrupts off. Whatever
//!    it removes from the tables in use, it removes from its TLB before it returns to ARM code. So a
//!    mapping that another vCPU doesn't find in them is not in use either: the owner is in the
//!    monitor, its ARM loads and stores are done, and its stores became visible before the removal
//!    did, as x86 keeps the order of stores.
//! 2. **A fill looks again after it has written**, with a full barrier between, at each word that its walk
//!    has read, and takes the entry back if one has changed. A vCPU that removes an ARM mapping writes, then has a full barrier,
//!    then looks into the others' tables. So either the fill sees the removal, or the look sees the
//!    entry. **The pages beside the one asked for** come in the same go where ARM's entries say the same of them,
//!    and the words of these are read again too: all stay, or none.
//! 3. **A `TLBI` for all vCPUs goes into a log** that each works through by itself: at a request,
//!    and before it uses a set of tables again. The `dsb` that follows interrupts only the vCPUs
//!    whose tables in use hold the mapping, and waits until they have worked through the log up to
//!    it. While it waits it works through the log itself, so two that wait for each other both go on.
//!    A vCPU that says it uses none, between [`Shadow::sleep`] and [`Shadow::wake`], is neither asked
//!    nor waited for. **Whatever else the monitor waits for another vCPU for**, it does so then, or
//!    calls [`Shadow::answer`] on each turn, or that one may be waiting for this.
//!    Nor is one waited for that was asked and that the host keeps off its CPU ([`Hardware::is_held`]): the request
//!    comes to it before it goes on.
//! 4. **A vCPU says which tables it uses** before it looks at the log for them, with a full barrier
//!    between, so a `dsb` that finds others in use knows that the log will be read.
//! 5. **An access that the monitor does by hand** walks ARM's tables and then uses the physical
//!    address, with nothing in the x86 tables to show for it. So it is announced, with a full barrier
//!    before the walk, and a `dsb` waits for those that had begun.
//! 6. **No `dsb` waits for a walk that `fill` makes**, so the tables under it may be given up and used
//!    for something else. What it says of an access, a fault above all, counts when a second look
//!    finds the same words. **Nor for one of [`Shadow::look`]**, which says what the tables say and has no use of it. It
//!    counts if no `TLBI` came into the log since it began: before a table is used for something else there is
//!    one for the entry that led there, and whoever reads the new words finds that in the log behind them.
//! 7. **A `TLBI` for this vCPU alone** drops only what ARM's tables no longer say, since an ARM CPU may walk
//!    them again right behind it. In the set in use that is found out at once, in the others when they are used
//!    again. One walk is enough for that: an entry that stays was there before it, so if another vCPU takes the
//!    mapping away meanwhile, the `TLBI` that tells of it is still to come from the log.
//!
//! **`LDTR` and `STTR`** run in ring 0 with EL0's rights, and nothing but the tables keeps them from a page
//! of the low half that is the kernel's alone. So a set starts open: it may have such pages, and units do
//! neither, as [`Shadow::low_end`] tells them. The first one done by hand closes it, for as long as the set
//! exists: such pages go, none comes, and units do the rest. All of it is this vCPU's own.
//!
//! 8. **What nobody has written isn't compared again.** Which of ARM's tables are written is known as the pages
//!    that they lie on are read-only here: [`watch`]. What the high half and each set are made from is in one list each: [`places`].
//!    What is written each time is compared with a copy of what it said last: [`copies`].
//!
//! `tests/race` runs all of this on a simulated machine.
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::{Range, RangeInclusive};
use core::sync::atomic::{Ordering, fence};

use regret::Bound;

use crate::regime::Regime;
use crate::walk::{Beside, Known, LEVELS, LastTable, Noted, Path, TOGETHER, Tables, Walker};
use crate::{Access, Fault, Leaf};

mod books;
mod copies;
mod had;
mod origins;
mod places;
mod watch;
mod wide;

use copies::Copies;
use had::Had;
use origins::Origins;
use places::{Parts, Places};
pub use watch::unwritten;
use watch::{Compared, Watch};
use wide::Wide;

/// The machine around the tables: words of memory that all vCPUs see, and this vCPU's TLB. The
/// words are read and written at once, and in the order x86 gives ordinary moves.
pub trait Hardware: Tables {
    fn load(&self, word: usize) -> u64;
    fn store(&self, word: usize, value: u64);
    /// Stores 0 to `words` words from `word` on.
    fn clear(&self, word: usize, words: usize);
    /// Loads `words` words from `from` on and stores them from `to` on.
    fn copy(&self, from: usize, to: usize, words: usize);
    /// Adds to a word and gives what it held. A full barrier.
    fn add(&self, word: usize, value: u64) -> u64;
    /// A full barrier: later loads happen after earlier stores are seen by all.
    fn fence(&self);
    /// The physical address of the frame at `word`, a multiple of 512 words.
    fn frame(&self, word: usize) -> u64;

    // Each of the five below is a full barrier, as INVLPG and a write of CR3 or CR4 are.

    /// Forgets the TLB's entry for the ARM address `va` in the tables in use, whatever its size, and a global one under
    /// every tag; and what the CPU remembers of the tables above it.
    fn forget(&self, va: u64);
    /// Forgets all but global entries of the tables in use, and what the CPU remembers of the tables.
    fn forget_space(&self);
    /// Forgets everything, under every tag.
    fn forget_all(&self);
    /// Uses the tables whose top frame is at physical `root`, with `tag` for their entries in the
    /// TLB. `keep`: what the TLB has under that tag may stay.
    fn use_tables(&self, root: u64, tag: u16, keep: bool);
    /// In a wide machine, behind [`Hardware::use_tables`]: with the rights of EL0 the CPU uses this top frame and tag in place of those, if there is
    /// one. Nothing that the TLB has under that tag may stay. Nor may it, for the one of the two that isn't in use, once something is forgotten.
    fn use_for_users(&self, top: Option<(u64, u16)>);

    /// Asks these vCPUs, a bit for each, to call [`Shadow::answer`].
    fn request(&self, cpus: u64);
    /// One turn of waiting for another vCPU.
    fn pause(&self);
    /// The same, for that one.
    #[track_caller]
    fn pause_for(&self, _cpu: usize) {
        self.pause();
    }

    /// Whether vCPU `cpu`, which was requested by now, is known to do nothing more in ARM code before it answers.
    /// `turns`: how often this wait has gone round so far.
    fn is_held(&self, _cpu: usize, _turns: u32) -> bool {
        false
    }

    /// The high half is about to go, as it has too many of the frames. For whoever counts.
    fn gives_up_high(&self) {}

    /// Where the machine has an ARM physical address.
    fn guest_physical(&self, pa: u64) -> u64;
    /// Whether ARM physical `pa` is ordinary memory.
    fn is_memory(&self, pa: u64) -> bool;
    /// Which of [`Shape::pages`] is at physical `at`, if one is. Those of 2 MiB at a multiple of that lie side by side.
    fn page(&self, at: u64) -> Option<usize>;
    /// The ARM physical address of one of [`Shape::pages`].
    fn address(&self, page: usize) -> u64;
    /// Whether all `len` bytes at ARM physical `pa` are a device's, and plain memory for the machine all the same.
    fn is_plain(&self, _pa: u64, _len: u64) -> bool {
        false
    }
}

/// How much room there is, the same for every vCPU of a machine.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub cpus: usize,
    /// Frames for each vCPU's tables, 4 KiB each. At least 16.
    pub frames: usize,
    /// Address spaces a vCPU keeps tables for, 2 to [`SETS`].
    pub sets: usize,
    /// Entries of the log of `TLBI`s. A vCPU that falls further behind throws its tables away.
    pub log: usize,
    /// Of the ARM system's memory, 4 KiB each, those of which it is known when they are written, a multiple of 512.
    pub pages: usize,
    /// After so many `TLBI`s of all that found one of ARM's tables unchanged it is worth knowing when it is written. At
    /// least 1.
    pub settled: u32,
    /// To watch more tables, a vCPU goes through all of its own, so many lines of eight entries at a time or a table's more. It
    /// hears no interrupt meanwhile.
    pub slice: u64,
}

/// Address spaces a vCPU can keep tables for.
pub const SETS: usize = 64;
/// Sets are looked up by the lowest bits of their ASID.
const GROUPS: usize = 64;
/// A set that missed more `TLBI`s that may concern any set starts empty. To look for the page of each took 410 to 515 cycles in macOS before there were
/// [bits](had) to ask first, and it mostly isn't there. An empty set takes a fault for each page that is used again, of 1 to 2 µs.
const RECENT: usize = 512;
/// So often [`Shadow::look`] tries before it has others wait for it.
const LOOKS: usize = 3;
/// So many of a vCPU's frames the high half always leaves to programs, or half of all if that is less: 2 GiB of pages of theirs. Those that
/// sleep fill whatever there is, so it is no loss if they have little more.
const LOW_FRAMES: usize = 1024;
/// The low half is told apart by pieces of 32 MiB, and those 128 GiB from each other count as one.
const PIECES: usize = 4096;
const PIECE_BITS: u32 = 25;

const LOG_WORDS: usize = 4;
/// The number the next entry of the log gets.
const HEAD: usize = 0;
const ENTRIES: usize = 8;
const CPU_WORDS: usize = 16;
/// In a vCPU's words: up to where its tables in use follow the log.
const FOLLOWED: usize = 0;
/// Which tables it uses: `Shadow::packed`, or 0 while it uses none.
const IN_USE: usize = 1;
/// Odd while the vCPU does an ARM access by hand.
const BY_HAND: usize = 2;
/// What [`BY_HAND`] was when the vCPU wrote its [`WAY`]: from then on it reads no more of ARM's tables until that is even.
const HAS_READ: usize = 3;
/// All that led it to the device's page where it is now: words of ARM's tables, each with its address before it.
const WAY: usize = 4;
const WAY_WORDS: usize = 2 * LEVELS;
/// What [`BY_HAND`] was when the vCPU knew that this access is to a device alone, and to nothing in the ARM system's memory.
const ELSEWHERE: usize = WAY + WAY_WORDS;
const _: () = assert!(ELSEWHERE < CPU_WORDS);
const WORDS: usize = 512;
/// What a vCPU has about each of its frames, by the words after one another. The next frame of its list.
const LINK: usize = 0;
/// Which [`LINE`]s of it have had an entry since it was empty, one bit each, so that nobody has to read or to clear
/// 4 KiB for a few. All others are 0, in free frames too.
const FILLED: usize = 1;
/// Of a table of the last level: [`LastTable::packed`] of ARM's that all its entries were compared with, or 0; and
/// what was known then of the page that has it, as [`watch`] says. Of a [spare](Set::spare) one the first is the next spare one. Of
/// one that a block of 2 MiB is [`SPLIT`] by the second is the first of its pages, by their numbers: it is never compared with a table of
/// ARM's, which would write over that.
const SEEN: usize = 2;
const STATE: usize = 3;
const ABOUT: usize = 4;
/// Entries that lie in one cache line.
const LINE: usize = 8;
/// Pages in 2 MiB.
const PAGES: usize = 1 << (LARGE_BITS - PAGE_BITS);
/// The bits of [`FILLED`] for a table's upper half.
const UPPER: u64 = !0 << 32;

impl Shape {
    /// Words before the first vCPU's: whole frames, zero at the start.
    pub const fn shared_words(&self) -> usize {
        (self.cpu(self.cpus, 0) + watch::SHARED).next_multiple_of(WORDS)
    }

    /// Words of a vCPU, a power of two: those about its frames and about [`Shape::pages`], then the frames. Physically
    /// contiguous.
    pub const fn cpu_words(&self) -> usize {
        ((self.before_frames() + self.frames) * WORDS).next_power_of_two()
    }

    /// Of these, so many are zero at the start: whole frames. Behind them may be anything, and nobody touches it before it is needed.
    pub const fn zero_words(&self) -> usize {
        self.before_frames() * WORDS
    }

    /// All words. Behind the vCPUs' there is one for each of [`Shape::pages`], zero at the start.
    pub const fn words(&self) -> usize {
        self.states() + self.pages
    }

    /// Where the words begin that say what is known of each page.
    pub const fn states(&self) -> usize {
        self.shared_words() + self.cpus * self.cpu_words()
    }

    const fn before_frames(&self) -> usize {
        (ABOUT * self.frames + watch::words(self.pages)).div_ceil(WORDS)
    }

    const fn cpu(&self, cpu: usize, word: usize) -> usize {
        ENTRIES + self.log * LOG_WORDS + cpu * CPU_WORDS + word
    }

    /// The words about a vCPU's frames, [`ABOUT`] for each.
    fn about(&self, cpu: usize) -> usize {
        self.shared_words() + cpu * self.cpu_words()
    }

    /// The first of a vCPU's frames, as a word.
    pub const fn pool(&self, cpu: usize) -> usize {
        self.shared_words() + cpu * self.cpu_words() + self.before_frames() * WORDS
    }
}

/// An address space as the ARM registers name it: its number, and its tables, so that a number used
/// for other tables before anyone was told is still another space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub asid: u16,
    /// The first table's address; `u64::MAX` with translation off.
    pub table: u64,
}

/// What a `TLBI` drops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    All,
    /// All that belongs to one address space alone.
    Space(u16),
    /// `len` bytes at `va`, sign-extended; in one address space and what is global there, or in all.
    Range {
        asid: Option<u16>,
        va: u64,
        len: u64,
    },
}

/// What came of a fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filled {
    /// The access can be tried again.
    Mapped,
    /// The access is allowed, but no x86 mapping may stand for this one: a device; in closed tables, a page
    /// of the low half that EL0 has no access to, which `LDTR` in ring 0 could reach; or an address of the
    /// low half that is not in x86's. The monitor does it with [`Shadow::by_hand`], which walks again: this
    /// answer may be out of date by then.
    ByHand(Leaf),
}

/// Something is wrong in the monitor itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failed {
    /// The access raises this at the ARM system.
    Arm(Fault),
    /// The ARM system maps an address where the monitor lives.
    Reserved,
    /// There are too few frames for a single mapping.
    Frames,
}

impl From<Fault> for Failed {
    fn from(fault: Fault) -> Failed {
        Failed::Arm(fault)
    }
}

// The x86 entry.
const PRESENT: u64 = 1;
const WRITE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
/// Accessed and dirty, set from the start: nobody reads them, and the CPU need not write them.
const USED: u64 = 1 << 5 | 1 << 6;
const LARGE: u64 = 1 << 7;
const GLOBAL: u64 = 1 << 8;
/// Ours: ARM calls the mapping global.
const ARM_GLOBAL: u64 = 1 << 9;
/// Ours, in an entry of the second level: it leads to a table, and stands for one page of 2 MiB all the same. Its 512
/// entries are all there, and come and go with it. So one page among them can be watched by itself.
const SPLIT: u64 = 1 << 11;
/// Ours: the size of the ARM mapping that this entry is a part of, in address bits.
const PART_OF: u32 = 52;
const NO_EXECUTE: u64 = 1 << 63;
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
/// The same of ARM's for a page. Of larger pages the lowest bits are 0.
const ARM_ADDRESS: u64 = 0x0000_ffff_ffff_f000;

const PAGE_BITS: u32 = 12;
const LARGE_BITS: u32 = 21;
const TOP: u32 = 4;
/// The width of the addresses of one half.
const HALF_BITS: u32 = 47;
/// More pages than this are not forgotten one by one.
const MANY: usize = 32;
const NONE: u64 = u64::MAX;

fn shift(level: u32) -> u32 {
    PAGE_BITS + 9 * (level - 1)
}

/// The address bits of the ARM mapping that an entry is a part of.
fn part_of(entry: u64) -> u32 {
    (entry >> PART_OF & 63) as u32
}

/// The address bits that an entry for a page covers.
fn size(entry: u64) -> u32 {
    if entry & (LARGE | SPLIT) != 0 {
        LARGE_BITS
    } else {
        PAGE_BITS
    }
}

/// Of a mapping, as much around `va` as one table's entries can hold: one of 2 MiB pages holds 1 GiB.
fn largest_part(leaf: Leaf, va: u64) -> Leaf {
    let bits = leaf.bits.min(30);
    let within = !((1u64 << bits) - 1);
    Leaf {
        va: va & within,
        pa: leaf.at(va) & within,
        bits,
        ..leaf
    }
}

/// Whether an access to this, the [`largest_part`] of a mapping, must be done by hand, as it does more than memory does.
fn is_device<H: Hardware>(h: &H, part: &Leaf) -> bool {
    part.allows.device && !h.is_plain(part.pa, 1 << part.bits)
}

/// ARM's tables with one word as it was.
struct One<'a, T> {
    tables: &'a T,
    at: u64,
    says: u64,
}

impl<T: Tables> Tables for One<'_, T> {
    fn read(&self, at: u64) -> Option<u64> {
        if at == self.at {
            Some(self.says)
        } else {
            self.tables.read(at)
        }
    }
}

/// Whether ARM's tables no longer say what an entry does, by the entry and its address, for addresses in order.
fn differs<H: Hardware>(
    h: &H,
    view: &View,
    walker: &mut Walker<'_, H>,
) -> impl FnMut(u64, u64) -> bool {
    let mut now = now(h, walker);
    move |entry, at| now(at, size(entry)) != Some(view.allowed(h, entry))
}

/// What ARM's tables say now of the page of so many address bits at an address, as the entry for it, if they have one that large or larger
/// there. For addresses in order.
fn now<H: Hardware, T: Tables>(
    h: &H,
    walker: &mut Walker<'_, T>,
) -> impl FnMut(u64, u32) -> Option<u64> {
    // The last mapping found: x86's entries for one lie side by side.
    let mut known: Option<Leaf> = None;
    move |at, own| {
        let leaf = match known {
            Some(leaf) if (at ^ leaf.va) >> leaf.bits == 0 => Ok(leaf),
            _ => walker.walk(at, false).map(|leaf| largest_part(leaf, at)),
        };
        known = leaf.ok();
        let leaf = known.filter(|leaf| leaf.bits >= own && !is_device(h, leaf))?;
        Some(value(h, &leaf, at, own))
    }
}

/// The entry for the page of `1 << own` bytes at `va`, a part of the mapping `leaf`.
fn value<H: Hardware>(h: &H, leaf: &Leaf, va: u64, own: u32) -> u64 {
    let flags = [
        (leaf.allows.write, WRITE),
        (leaf.allows.user, USER),
        (own == LARGE_BITS, LARGE),
        (leaf.allows.global, ARM_GLOBAL),
        // The high half is the same for all sets, so what is forgotten of it must be forgotten under
        // the tag of each: x86 does that for global entries. The pages that ARM calls private there
        // go before another address space is entered. A mapping of the low half is never global, even
        // where ARM's is: another set may hold it, and only the tables in use are looked at when it
        // goes.
        (is_high(va), GLOBAL),
    ];
    let always = PRESENT | USED | NO_EXECUTE | u64::from(leaf.bits) << PART_OF;
    let flags = flags
        .into_iter()
        .fold(always, |all, (on, flag)| if on { all | flag } else { all });
    h.guest_physical(leaf.at(va)) | flags
}

/// Which bits of a word are 1.
fn ones(mut left: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        let bit = left.trailing_zeros() as usize;
        left &= left.checked_sub(1)?;
        Some(bit)
    })
}

fn is_high(va: u64) -> bool {
    va >> 63 != 0
}

/// ARM's table of the last level that a page of 16 KiB comes from, if `of` [says so](LastTable::packed).
fn last_table(leaf: &Leaf, of: u64) -> Option<u64> {
    (leaf.bits == 14 && of != 0).then_some(of & ADDRESS)
}

/// The two halves of the ARM system's addresses, by how many bits each has here.
#[derive(Clone, Copy, Debug)]
struct Halves {
    bits: u32,
}

impl Halves {
    /// The first and the last address of the low one.
    const fn low(self) -> (u64, u64) {
        (0, (1 << self.bits) - 1)
    }

    const fn high(self) -> (u64, u64) {
        (!0 << self.bits, !0)
    }

    /// The first and last address of a range within the half it begins in. Beyond the half's end there is
    /// nothing, and the same bits of an address name an entry of the tables again.
    fn within(self, va: u64, len: u64) -> Option<(u64, u64)> {
        let last = va.saturating_add(len.checked_sub(1)?);
        let (first, last) = if is_high(va) {
            (va.max(self.high().0), last)
        } else {
            (va, last.min(self.low().1))
        };
        (first <= last).then_some((first, last))
    }
}

/// The pieces that a part of the low half touches.
fn pieces((first, last): (u64, u64)) -> impl Iterator<Item = usize> {
    let all = first >> PIECE_BITS..=last >> PIECE_BITS;
    all.take(PIECES).map(|piece| piece as usize % PIECES)
}

/// The addresses of [`Shadow::keep_apart`].
#[derive(Debug)]
struct Apart(Vec<RangeInclusive<u64>>);

#[derive(Clone, Copy, Debug)]
struct Set {
    key: Option<Key>,
    root: usize,
    /// The set's frames but the root, linked.
    frames: u64,
    /// The spare ones among these, linked: no entry leads to them any more, and the CPU, once it uses the set, has forgotten all that
    /// it knew of them. The set's next tables are made of them. They stay among its frames until then, as a
    /// [pass](watch) may stand at one of them.
    spare: u64,
    /// How many of [`Shadow::for_all`] the set has followed, while it is not in use.
    followed: u64,
    /// When it was last put to use.
    used: u64,
    /// The TLB may hold what the tables don't.
    stale: bool,
    /// The high half's entries in the root are those of this time.
    high: u64,
    /// Units do `LDTR` here, so it has no page of the low half that EL0 has no access to.
    closed: bool,
    /// While it is open: it may have one.
    kernels: bool,
    /// A `TLBI` for this vCPU alone was about this part of the low half, first and last address, while the set
    /// was not in use: what it has there is compared with ARM's tables before it is used again.
    doubtful: Option<(u64, u64)>,
}

/// What is known of a set that few ask for.
#[derive(Debug)]
struct OfSet {
    /// The places of its last level.
    parts: Parts,
    /// Where it has had global pages.
    had: Had,
}

/// One vCPU's tables, for that vCPU alone. It is handed on by value on a stack of the monitor, once for each function on the
/// way, so all that there is many of lies on the heap.
#[derive(Debug)]
pub struct Shadow {
    shape: Shape,
    cpu: usize,
    /// [`Shape::pool`] and [`Shape::about`] of this vCPU.
    pool: usize,
    about: usize,
    sets: Box<[Set; SETS]>,
    /// The set in use.
    now: usize,
    /// Free frames, linked: those that have been in use, then the others in their order.
    free: u64,
    /// How many are not, if that is counted.
    taken: u64,
    /// The first of the others, which hold anything.
    fresh: usize,
    /// A frame whose upper half is what every root's should be, and the frames below it.
    high_root: usize,
    high_frames: u64,
    /// How many those are.
    high_count: usize,
    /// The spare ones among them, as a set has them.
    high_spare: u64,
    high_time: u64,
    /// The high half holds mappings that are not global: those of this address space, the one in use.
    high_private: Option<u16>,
    /// The high half's entry that is not the ARM system's: its index and value.
    reserved: Option<(usize, u64)>,
    clock: u64,
    /// Up to where this vCPU follows the log.
    followed: u64,
    /// The last `TLBI`s that may concern the low half of any set, and how many there were. A set that is not in
    /// use follows these as it is put to use, and those for its ASID alone at once.
    for_all: Box<[Op; RECENT]>,
    for_all_count: u64,
    /// Where the low half has had pages that ARM calls global since [`Shadow::drop_all`]: a bit for each of its
    /// [`pieces`]. A `TLBI` for any ASID drops them, and macOS has them in a few parts of every program.
    globals: Box<[u64; PIECES / 64]>,
    origins: Origins,
    /// The sets of each group of ASIDs, one bit each.
    holders: Box<[u64; GROUPS]>,
    /// The `TLBI`s of this vCPU that no `dsb` has finished: the first few, and the log's number
    /// after the last.
    waiting: [Op; 8],
    waiting_count: usize,
    /// Between [`Shadow::sleep`] and [`Shadow::wake`].
    asleep: bool,
    waiting_for: u64,
    watch: Watch,
    places: Places,
    copies: Copies,
    of_sets: Box<[OfSet]>,
    /// How the last walk for a fault in the low and in the high half got to its last table. The next one mostly gets to the same.
    paths: [Option<Path>; 2],
    /// The last walks to pages of devices, each at a place that its address gives it: an access of one is done by hand each time,
    /// and a driver does many of the same page.
    devices: Box<[Option<Known>; DEVICES]>,
    /// See [`Shadow::keep_apart`].
    apart: Option<Box<Apart>>,
    halves: Halves,
    /// What only a wide machine has.
    wide: Option<Box<Wide>>,
}

const _: () = assert!(size_of::<Shadow>() <= 1536);

/// `N` times the same, made on the heap: `Box::new` would have them on the stack first.
fn many<T: Clone, const N: usize>(value: T) -> Box<[T; N]> {
    match vec![value; N].into_boxed_slice().try_into() {
        Ok(all) => all,
        Err(_) => unreachable!("a vector of another length"),
    }
}

/// How many walks to devices are kept.
const DEVICES: usize = 16;

/// Where the one of this address is kept.
fn device_at(va: u64) -> usize {
    // By pages of 16 KiB. A driver's lie side by side, and those of two as far apart as whatever.
    (va >> 14 ^ va >> 18 ^ va >> 23) as usize % DEVICES
}

struct NoFrame;

/// What is compared with ARM's tables.
#[derive(Clone, Copy, PartialEq, Eq)]
enum What {
    All,
    /// Of what ARM's tables of the last level say, nothing.
    Blocks,
}

/// What a walk leads to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Found {
    /// A page that the x86 tables may have.
    Page(Leaf),
    ByHand(Leaf),
}

impl Shadow {
    /// Makes the tables of vCPU `cpu`, empty, on words that [are zero](Shape::zero_words). `reserved`: an entry of the top level
    /// that every set has, by its index.
    pub fn new<H: Hardware>(
        h: &H,
        shape: Shape,
        cpu: usize,
        reserved: Option<(usize, u64)>,
    ) -> Shadow {
        assert!(shape.frames >= 16 && (2..=SETS).contains(&shape.sets) && shape.log > 0);
        assert!(shape.cpus <= u64::BITS as usize && cpu < shape.cpus);
        assert!(reserved.is_none_or(|(index, _)| index < WORDS));
        let empty = Set {
            key: None,
            root: 0,
            frames: NONE,
            spare: NONE,
            followed: 0,
            used: 0,
            stale: false,
            high: 0,
            closed: false,
            kernels: false,
            doubtful: None,
        };
        let mut s = Shadow {
            shape,
            cpu,
            pool: shape.pool(cpu),
            about: shape.about(cpu),
            sets: many(empty),
            now: 0,
            free: NONE,
            taken: shape.frames as u64,
            fresh: 1,
            high_root: 0,
            high_frames: NONE,
            high_count: 0,
            high_spare: NONE,
            high_time: 1,
            high_private: None,
            reserved,
            clock: 0,
            followed: h.load(HEAD),
            for_all: many(Op::All),
            for_all_count: 0,
            globals: many(0),
            origins: Origins::new(),
            holders: many(0),
            waiting: [Op::All; 8],
            waiting_count: 0,
            asleep: false,
            waiting_for: 0,
            watch: Watch::new(&shape, cpu),
            places: Places::new(),
            // The high half has some as if it were a set.
            copies: Copies::new(cpu, shape.sets + 1),
            of_sets: (0..shape.sets)
                .map(|_| OfSet {
                    parts: Parts::of_a_set(),
                    had: Had::NONE,
                })
                .collect(),
            paths: [None; 2],
            devices: many(None),
            apart: None,
            halves: Halves { bits: HALF_BITS },
            wide: None,
        };
        for frame in (1..shape.frames).rev() {
            s.release(h, frame);
        }
        h.clear(s.word(s.high_root, 0), WORDS);
        s.reserve(h);
        h.store(shape.cpu(cpu, FOLLOWED), s.followed);
        s
    }

    fn word(&self, frame: usize, index: usize) -> usize {
        self.pool + frame * WORDS + index
    }

    fn physical<H: Hardware>(&self, h: &H, frame: usize) -> u64 {
        h.frame(self.pool) + ((frame as u64) << PAGE_BITS)
    }

    fn release<H: Hardware>(&mut self, h: &H, frame: usize) {
        h.store(self.about(frame, LINK), self.free);
        self.free = frame as u64;
        self.taken -= u64::from(regret::ON);
    }

    /// A zeroed frame.
    fn take<H: Hardware>(&mut self, h: &H) -> Result<usize, NoFrame> {
        if self.free == NONE {
            return Err(NoFrame);
        }
        let frame = self.free as usize;
        self.free = h.load(self.about(frame, LINK));
        self.taken += u64::from(regret::ON);
        regret::filled(Bound::Frames, self.taken, self.shape.frames as u64);
        if frame < self.fresh {
            self.clear(h, frame, !0);
        } else {
            h.clear(self.word(frame, 0), WORDS);
            self.fresh = frame + 1;
        }
        // It may come to stand for other addresses, and so for another page of the same table.
        h.store(self.about(frame, SEEN), 0);
        Ok(frame)
    }

    /// The same, for the tables in use: their high half, or the low one.
    fn take_for<H: Hardware>(&mut self, h: &H, high: bool) -> Result<usize, NoFrame> {
        let whose = (!high).then_some(self.now);
        let spare = *self.spare(whose);
        if spare != NONE {
            let frame = spare as usize;
            *self.spare(whose) = h.load(self.about(frame, SEEN));
            self.clear(h, frame, !0);
            h.store(self.about(frame, SEEN), 0);
            return Ok(frame);
        }
        let new = self.take(h)?;
        let list = if high {
            self.high_count += 1;
            &mut self.high_frames
        } else {
            &mut self.sets[self.now].frames
        };
        let next = core::mem::replace(list, new as u64);
        h.store(self.about(new, LINK), next);
        Ok(new)
    }

    /// Clears those of these [`LINE`]s of a frame that have had an entry: a table mostly has a few.
    fn clear<H: Hardware>(&self, h: &H, frame: usize, lines: u64) {
        let filled = h.load(self.filled(frame));
        for line in ones(filled & lines) {
            h.clear(self.word(frame, line * LINE), LINE);
        }
        h.store(self.filled(frame), filled & !lines);
    }

    /// Gives the high half that all sets share its entry that is not the ARM system's.
    fn reserve<H: Hardware>(&self, h: &H) {
        if let Some((index, value)) = self.reserved
            && self.wide.is_none()
        {
            self.put(h, self.high_root, index, value);
        }
    }

    fn about(&self, frame: usize, what: usize) -> usize {
        self.about + ABOUT * frame + what
    }

    /// The word that says which parts of a frame have entries.
    fn filled(&self, frame: usize) -> usize {
        self.about(frame, FILLED)
    }

    /// Writes an entry. Whoever finds it also finds that there is something in its line.
    fn put<H: Hardware>(&self, h: &H, table: usize, index: usize, entry: u64) {
        self.fill_line(h, table, index);
        h.store(self.word(table, index), entry);
    }

    /// Writes the entries of one mapping, `first` and what follows from it, if there is nothing yet. Whether it did.
    fn put_all<H: Hardware>(&self, h: &H, table: usize, entries: Range<usize>, first: u64) -> bool {
        let filled = h.load(self.filled(table));
        let lines = !0 << (entries.start / LINE) & !0 >> (63 - (entries.end - 1) / LINE);
        // Lines that never had an entry needn't be looked at, and mostly are in no cache.
        if filled & lines != 0 {
            let mut words = entries.clone().map(|index| self.word(table, index));
            if words.any(|word| h.load(word) != 0) {
                return false;
            }
        }
        if filled & lines != lines {
            h.store(self.filled(table), filled | lines);
        }
        for (entry, index) in (first..).step_by(1 << size(first)).zip(entries) {
            h.store(self.word(table, index), entry);
        }
        true
    }

    /// An entry in the line of this one is about to be written.
    fn fill_line<H: Hardware>(&self, h: &H, table: usize, index: usize) {
        let word = self.filled(table);
        let (filled, line) = (h.load(word), 1 << (index / LINE));
        if filled & line == 0 {
            h.store(word, filled | line);
        }
    }

    /// Gives back a list of frames.
    fn release_all<H: Hardware>(&mut self, h: &H, mut list: u64) {
        while list != NONE {
            let frame = list as usize;
            list = h.load(self.about(frame, LINK));
            self.release(h, frame);
        }
    }

    /// Empties the set in use, but for the high half.
    fn drop_low<H: Hardware>(&mut self, h: &H) {
        let set = self.now;
        self.empty(h, set);
        h.forget_space();
    }

    /// Takes everything out of a set's low half. The TLB is the caller's to see to.
    fn empty<H: Hardware>(&mut self, h: &H, set: usize) {
        let root = self.sets[set].root;
        if self.wide.is_some() {
            self.empty_wide(h, set);
        } else {
            self.clear(h, root, !UPPER);
        }
        self.watch.dropped(Some(set));
        let list = core::mem::replace(&mut self.sets[set].frames, NONE);
        self.sets[set].spare = NONE;
        self.release_all(h, list);
        self.sets[set].kernels = false;
        self.sets[set].doubtful = None;
        let half = self.of_sets[set].parts.half();
        self.of_sets[set].parts.begin(half);
        self.of_sets[set].had = Had::NONE;
    }

    /// Empties the high half of all sets.
    fn drop_high<H: Hardware>(&mut self, h: &H) {
        // No CPU uses this table, so it may be without the reserved entry meanwhile.
        self.clear(h, self.high_root, !0);
        self.reserve(h);
        self.high_time += 1;
        self.high_private = None;
        self.places.clear();
        if self.sets[self.now].key.is_some() {
            self.renew_high(h, self.now);
        }
        self.watch.dropped(None);
        let list = core::mem::replace(&mut self.high_frames, NONE);
        self.high_count = 0;
        self.high_spare = NONE;
        self.release_all(h, list);
        h.forget_all();
    }

    /// Gives a root the high half's present entries.
    fn renew_high<H: Hardware>(&mut self, h: &H, set: usize) {
        if self.wide.is_some() {
            self.renew_top(h, set);
            self.sets[set].high = self.high_time;
            return;
        }
        let root = self.sets[set].root;
        let new = h.load(self.filled(self.high_root)) & UPPER;
        let old = h.load(self.filled(root));
        h.store(self.filled(root), new | old);
        for line in ones(new | old & UPPER) {
            let word = line * LINE;
            h.copy(self.word(self.high_root, word), self.word(root, word), LINE);
        }
        h.store(self.filled(root), new | old & !UPPER);
        self.sets[set].high = self.high_time;
    }

    /// Everything goes: the registers that say how to read ARM's tables have changed.
    pub fn drop_all<H: Hardware>(&mut self, h: &H) {
        for set in 0..self.shape.sets {
            if self.sets[set].key.is_some() && set != self.now {
                self.discard(h, set);
            }
        }
        if self.sets[self.now].key.is_some() {
            self.drop_low(h);
        }
        self.globals.fill(0);
        self.origins.forget();
        self.drop_high(h);
    }

    /// Tells that the pages of a set go for want of something, or those of the high half without one.
    fn regret<H: Hardware>(&self, h: &H, bound: Bound, set: Option<usize>) {
        if !regret::ON {
            return;
        }
        let (root, part, key) = match set {
            Some(set) => (self.sets[set].root, self.halves.low(), self.sets[set].key),
            None => (self.high_root, self.halves.high(), None),
        };
        if key.is_none() && set.is_some() {
            return;
        }
        let mut last = None;
        self.view(h)
            .visit(h, (root, TOP), 1, part, &mut |_, _, at| {
                let name = self.named(key, at);
                if last != Some(name) {
                    last = Some(name);
                    regret::thrown(bound, name);
                }
            });
    }

    /// The name of the page of 16 KiB at `va`, in the low half of a space.
    fn named(&self, key: Option<Key>, va: u64) -> u64 {
        let (asid, table) = key.map_or((0, 0), |key| (key.asid, key.table));
        regret::hash(&[self.cpu as u64, asid.into(), table, va >> 14])
    }

    /// The page at `va` is mapped, by a fault at `since`, by [`regret::now`].
    fn has_again(&self, (va, part): (u64, &Leaf), since: u64) {
        if !regret::ON {
            return;
        }
        // An entry is for 2 MiB at the most.
        let va = va & !((1 << part.bits.min(LARGE_BITS)) - 1);
        let name = self.named(self.sets[self.now].key.filter(|_| !is_high(va)), va);
        for bound in [Bound::Spaces, Bound::Frames, Bound::Missed] {
            regret::needed(bound, name).took(since);
        }
    }

    /// Gives up a set that is not in use.
    fn discard<H: Hardware>(&mut self, h: &H, set: usize) {
        self.empty(h, set);
        self.release(h, self.sets[set].root);
        self.release_tops(h, set);
        if let Some(key) = self.sets[set].key.take() {
            self.holders[usize::from(key.asid) % GROUPS] &= !(1 << set);
        }
        self.sets[set].stale = true;
    }

    /// Frees frames, the dearest last: the set that was in use the longest time ago, and the set in use if there is no other. The high
    /// half stays, as every program needs it and it takes thousands of faults to come back, but for one that leaves the low halves less
    /// than [`LOW_FRAMES`]. A kernel may come to more and more of it, up to all but one or two frames. Those are too few for a page of
    /// the low half, which needs a table of each level: whoever asked would take them and have them taken back for ever. With what the
    /// high half leaves here, the low half always finds enough once all else is gone.
    fn make_room<H: Hardware>(&mut self, h: &H) -> Result<(), Failed> {
        if self.high_count > self.shape.frames - LOW_FRAMES.min(self.shape.frames / 2) {
            self.regret(h, Bound::Frames, None);
            h.gives_up_high();
            self.drop_high(h);
            return Ok(());
        }
        let oldest = (0..self.shape.sets)
            .filter(|&n| n != self.now && self.sets[n].key.is_some())
            .min_by_key(|&n| self.sets[n].used);
        if let Some(set) = oldest {
            self.regret(h, Bound::Frames, Some(set));
            self.discard(h, set);
        } else if self.sets[self.now].frames != NONE {
            self.regret(h, Bound::Frames, Some(self.now));
            self.drop_low(h);
        } else {
            return Err(Failed::Frames);
        }
        Ok(())
    }

    fn packed(&self, set: usize) -> u64 {
        1 << 63
            | (self.sets[set].root as u64) << 16
            | self.sets[set].key.map_or(0, |k| u64::from(k.asid))
    }

    /// Uses the tables of the address space `key`, those from the last time if they are still there. `regime`
    /// says how to read ARM's from now on.
    ///
    /// # Errors
    /// There are too few frames.
    pub fn enter<H: Hardware>(&mut self, h: &H, regime: &Regime, key: Key) -> Result<(), Failed> {
        let old = self.now;
        self.places.follow(regime);
        if self.sets[old].key == Some(key) {
            self.of_sets[old].parts.follow(regime.low);
            return Ok(());
        }
        // While the old tables are still in use: once they have no high half either, the CPU cannot
        // load from it again what is forgotten here.
        if self.high_private.is_some_and(|asid| asid != key.asid) {
            self.drop_high(h);
        }
        self.keep_for_others(h);
        if self.has_open_low() {
            self.keep_again(h, false);
        }
        self.sets[old].followed = self.for_all_count;
        self.clock += 1;
        let sets = 0..self.shape.sets;
        let found = self.held(key.asid).find(|&n| self.sets[n].key == Some(key));
        let set = if let Some(set) = found {
            set
        } else {
            let place = match sets
                .clone()
                .find(|&n| n != old && self.sets[n].key.is_none())
            {
                Some(place) => place,
                None => {
                    let others = sets.filter(|&n| n != old);
                    let place = others
                        .min_by_key(|&n| self.sets[n].used)
                        .ok_or(Failed::Frames)?;
                    self.regret(h, Bound::Spaces, Some(place));
                    self.discard(h, place);
                    place
                }
            };
            let root = loop {
                match self.take(h) {
                    Ok(root) => break root,
                    Err(NoFrame) => self.make_room(h)?,
                }
            };
            if self.wide.is_some() {
                let top = loop {
                    match self.take(h) {
                        Ok(top) => break top,
                        Err(NoFrame) => self.make_room(h)?,
                    }
                };
                self.set_top(place, top);
            }
            let new = &mut self.sets[place];
            (new.key, new.root, new.frames, new.high) = (Some(key), root, NONE, 0);
            // The kernel's own pages of the low half are done by hand in a wide machine.
            (new.closed, new.kernels) = (self.wide.is_some(), false);
            new.followed = self.for_all_count;
            self.of_sets[place].parts.begin(regime.low);
            self.holders[usize::from(key.asid) % GROUPS] |= 1 << place;
            if regret::ON {
                let used = self.sets.iter().filter(|set| set.key.is_some()).count();
                regret::filled(Bound::Spaces, used as u64, self.shape.sets as u64);
            }
            place
        };
        self.now = set;
        self.sets[set].used = self.clock;
        if !self.asleep {
            h.store(self.shape.cpu(self.cpu, IN_USE), self.packed(set));
        }
        let mut keep = !self.sets[set].stale;
        if self.sets[set].followed != self.for_all_count {
            keep &= !self.catch_up(h, set);
        }
        if let Some((va, last)) = self.sets[set].doubtful.take() {
            keep &= !self.compare_low(h, regime, set, (va, last), false);
        }
        if self.sets[set].high != self.high_time {
            self.renew_high(h, set);
        }
        self.sets[set].stale = false;
        // A full barrier too: whoever still finds the old tables in use, and so doesn't ask, has its `TLBI` in
        // the log by the time that is looked into below. No ARM code runs before that.
        let top = self.top(set).unwrap_or(self.sets[set].root);
        h.use_tables(self.physical(h, top), set as u16 + 1, keep);
        self.use_own(h);
        self.answer(h);
        Ok(())
    }

    /// Goes through the `TLBI`s that a set has missed, or empties it if they are too many. Whether anything went. By itself, so that
    /// a set that has missed none pays nothing for it.
    #[inline(never)]
    fn catch_up<H: Hardware>(&mut self, h: &H, set: usize) -> bool {
        let followed = self.sets[set].followed;
        let missed = self.for_all_count - followed;
        regret::filled(Bound::Missed, missed, RECENT as u64);
        if missed > RECENT as u64 {
            self.regret(h, Bound::Missed, Some(set));
            self.empty(h, set);
            return true;
        }
        let mut any = false;
        for number in followed..self.for_all_count {
            let op = self.for_all[number as usize % RECENT];
            any |= self.may_concern(set, &op) && self.apply_low(h, set, &op, false);
        }
        any
    }

    /// Whether a `TLBI` that a set has missed may take anything from it. One for another space is among these only as global
    /// pages are near, of whatever space, and then this mostly spares a walk.
    fn may_concern(&self, set: usize, op: &Op) -> bool {
        match *op {
            Op::Range {
                asid: Some(asid),
                va,
                len,
            } if self.sets[set].key.is_some_and(|key| key.asid != asid) => self
                .halves
                .within(va, len)
                .is_some_and(|part| self.of_sets[set].had.may_have(part)),
            _ => true,
        }
    }

    /// Units may do `LDTR` and `STTR` of addresses below this, and must leave the others to be done by hand:
    /// 0, or in a closed address space the end of the low half. It changes with [`Shadow::enter`] and
    /// [`Shadow::close`] alone.
    pub fn low_end(&self) -> u64 {
        if self.sets[self.now].closed {
            self.halves.low().1 + 1
        } else {
            0
        }
    }

    /// Whether EL1, with PAN set, finds nothing in the tables in use that another space may have otherwise: no
    /// page of the high half is for one ASID alone, and none of the low half is the kernel's.
    pub fn keeps_from_el1(&self) -> bool {
        self.high_private.is_none() && !self.sets[self.now].kernels
    }

    /// An `LDTR` or `STTR` of the low half is about to be done by hand. From now on units do them here.
    pub fn close<H: Hardware>(&mut self, h: &H) {
        self.sets[self.now].closed = true;
        if self.sets[self.now].kernels {
            self.drop_low(h);
        }
    }

    /// Works through the log, for the tables in use. What a request asks for; also right at any
    /// other time.
    pub fn answer<H: Hardware>(&mut self, h: &H) {
        let head = h.load(HEAD);
        if head == self.followed {
            return;
        }
        for number in self.followed..head {
            let Some(op) = self.read_op(h, number, head) else {
                self.regret(h, Bound::Missed, Some(self.now));
                self.regret(h, Bound::Missed, None);
                self.drop_low(h);
                self.drop_high(h);
                // The other sets have missed too much too.
                self.for_all_count += RECENT as u64 + 1;
                break;
            };
            self.apply(h, &op);
        }
        self.followed = head;
        h.store(self.shape.cpu(self.cpu, FOLLOWED), head);
    }

    /// The sets whose ASID may be this.
    fn held(&self, asid: u16) -> impl Iterator<Item = usize> + use<> {
        ones(self.holders[usize::from(asid) % GROUPS])
    }

    /// Whether a page of the low half that ARM calls global may touch a range of it.
    fn has_globals(&self, va: u64, len: u64) -> bool {
        self.halves.within(va, len).is_some_and(|part| {
            pieces(part).any(|piece| self.globals[piece / 64] >> (piece % 64) & 1 != 0)
        })
    }

    /// This vCPU runs no ARM code until [`Shadow::wake`], and need not be asked meanwhile.
    pub fn sleep<H: Hardware>(&mut self, h: &H) {
        self.keep_for_others(h);
        self.asleep = true;
        h.store(self.shape.cpu(self.cpu, IN_USE), 0);
    }

    /// The end of [`Shadow::sleep`]. It has a full barrier, and then a look at what the vCPU has missed.
    pub fn wake<H: Hardware>(&mut self, h: &H) {
        self.asleep = false;
        h.store(self.shape.cpu(self.cpu, IN_USE), self.packed(self.now));
        h.fence();
        self.answer(h);
    }

    /// A `TLBI` for this vCPU alone, done at once. An ARM CPU may walk its tables again right behind it, so
    /// what they still say stays. macOS does one over gigabytes at most switches between programs, as a rule
    /// for nothing that has changed.
    pub fn invalidate_here<H: Hardware>(&mut self, h: &H, regime: &Regime, op: Op) {
        if op == Op::All {
            self.watch_again(h, regime);
        }
        let (low, high) = match op {
            Op::All | Op::Space(_) => (Some(self.halves.low()), Some(self.halves.high())),
            Op::Range { va, len, .. } => match self.halves.within(va, len) {
                Some(part) if is_high(va) => (None, Some(part)),
                part => (part, None),
            },
        };
        let about = |key: Key| !matches!(op, Op::Space(asid) if asid != key.asid);
        if let Some((va, last)) = low {
            let others = self.sets[..self.shape.sets].iter_mut().enumerate();
            for (_, set) in others.filter(|&(n, _)| n != self.now) {
                if set.key.is_some_and(about) {
                    let old = set.doubtful.unwrap_or((va, last));
                    set.doubtful = Some((old.0.min(va), old.1.max(last)));
                }
            }
            let now = self.sets[self.now];
            if now.key.is_some_and(about) {
                self.compare_low(h, regime, self.now, (va, last), true);
            }
        }
        // All sets share it. Its pages of one space are those of the set in use.
        if let Some(part) = high
            && !matches!(op, Op::Space(asid) if self.high_private != Some(asid))
        {
            if op == Op::All {
                self.compare_high(h, regime);
            } else {
                self.compare(h, regime, None, part, (true, What::All));
            }
        }
    }

    /// Drops the mappings of a set between two addresses that ARM's tables no longer have like that. Whether any went.
    fn compare_low<H: Hardware>(
        &mut self,
        h: &H,
        regime: &Regime,
        set: usize,
        part: (u64, u64),
        loaded: bool,
    ) -> bool {
        if part == self.halves.low() {
            self.compare_set(h, regime, set, loaded)
        } else {
            self.compare(h, regime, Some(set), part, (loaded, What::All))
        }
    }

    /// Drops the mappings between two addresses that ARM's tables no longer have like that. What was doubtful
    /// before now is not any more: a later change comes with a `TLBI` of its own. `whose` and `loaded`: as for
    /// [`Shadow::drop_range`]. Whether anything went.
    fn compare<H: Hardware>(
        &mut self,
        h: &H,
        regime: &Regime,
        whose: Option<usize>,
        part: (u64, u64),
        what: (bool, What),
    ) -> bool {
        self.compare_by(h, &mut Walker::new(h, regime), whose, part, what)
    }

    /// [`Shadow::compare`], with what the walker has found already.
    fn compare_by<H: Hardware>(
        &mut self,
        h: &H,
        walker: &mut Walker<'_, H>,
        whose: Option<usize>,
        part: (u64, u64),
        (loaded, what): (bool, What),
    ) -> bool {
        let (view, mut gone) = (self.view(h), false);
        let (root, mut spare) = (self.root(whose), *self.spare(whose));
        // ARM's table of the last level that was looked at last: it is for more than one of ours.
        let mut last: Option<LastTable> = None;
        self.copies.begin();
        let owner = whose.unwrap_or(self.shape.sets);
        // By what the last level's tables and 2 MiB pages are for.
        view.visit(h, (root, TOP), 2, part, &mut |word, entry, at| {
            let end = at | ((1 << LARGE_BITS) - 1);
            let here = (at.max(part.0), end.min(part.1));
            if entry & (LARGE | SPLIT) != 0 {
                // The 2 MiB pages of a block are there together, as are those that a table has for one page of ARM's. So
                // the first says it for all, if the range has it. A kernel maps all memory by blocks.
                let first = at & !((1 << part_of(entry)) - 1);
                if (first == at || first < part.0) && differs(h, &view, walker)(entry, at) {
                    let table = ((word - view.pool) / WORDS, 2);
                    gone |= view.drop_where(h, table, here, (loaded, &mut spare), |_, _| true);
                }
                return;
            }
            if what == What::Blocks {
                return;
            }
            let table = view.next(entry);
            if last.is_none_or(|last| at < last.va || at > last.end()) {
                last = walker.last_table(at, false);
            }
            // Another one may be there than the list says, and be known to this table of ours. What comes from there
            // later is then no news to anybody.
            if let Some(of) = &last {
                match whose {
                    Some(set) => self.of_sets[set].parts.doubt(at, of.packed()),
                    None => self.places.doubt(at, of.packed()),
                }
            }
            let compared = match &last {
                Some(of) => match Compared::begin(h, &self.watch, &view, (table, at), of) {
                    Some(begun) => Some(begun),
                    None => return,
                },
                None => None,
            };
            let is_whole = here == (at, end);
            // A copy is of whole lines of ARM's, which are for more than a few pages may be.
            let copy = match &last {
                Some(of) if is_whole => self.copies.of(owner, of, at).map(|copy| (of, copy)),
                _ => None,
            };
            let same = match copy {
                Some(copy) => view.is_as_copied(h, walker, (table, at), copy),
                None => view.is_same(h, walker, table, here),
            };
            if let Some(compared) = compared
                && is_whole
            {
                compared.end(h, &self.watch, same);
            }
            if !same {
                let differs = differs(h, &view, walker);
                gone |= view.drop_where(h, (table, 1), here, (loaded, &mut spare), differs);
            }
        });
        *self.spare(whose) = spare;
        gone
    }

    /// A `TLBI` for all vCPUs. Done when [`Shadow::finish`] returns.
    pub fn invalidate<H: Hardware>(&mut self, h: &H, op: Op) {
        let number = h.add(HEAD, 1);
        let at = ENTRIES + number as usize % self.shape.log * LOG_WORDS;
        let (kind, asid, va, len) = match op {
            Op::All => (0, 0, 0, 0),
            Op::Space(asid) => (1, asid, 0, 0),
            Op::Range {
                asid: Some(asid),
                va,
                len,
            } => (2, asid, va, len),
            Op::Range {
                asid: None,
                va,
                len,
            } => (3, 0, va, len),
        };
        // Whoever had this place a round ago may have been stopped before it wrote. Two writers at
        // once would leave a mixture of both, and readers waiting for ever.
        let before = number.checked_sub(self.shape.log as u64);
        while h.load(at) != before.map_or(0, |n| n + 1) {
            h.pause();
        }
        h.store(at, 0);
        h.store(at + 1, kind | u64::from(asid) << 16);
        h.store(at + 2, va);
        h.store(at + 3, len);
        h.store(at, number + 1);
        if let Some(place) = self.waiting.get_mut(self.waiting_count) {
            *place = op;
        }
        self.waiting_count += 1;
        self.waiting_for = number + 1;
    }

    /// Whether a `dsb` has something to wait for.
    pub fn unfinished(&self) -> bool {
        self.waiting_count != 0
    }

    /// The `dsb` after [`Shadow::invalidate`]: when it returns, no vCPU uses what was dropped, and
    /// all that they did with it is done.
    ///
    /// `others`, a bit for each, are vCPUs that are to be asked too, for something else that nobody waits for here.
    pub fn finish<H: Hardware>(&mut self, h: &H, others: u64) {
        let mut asked = 0u64;
        if self.waiting_count != 0 {
            h.fence();
            for cpu in (0..self.shape.cpus).filter(|&cpu| cpu != self.cpu) {
                if h.load(self.shape.cpu(cpu, FOLLOWED)) < self.waiting_for && self.may_use(h, cpu)
                {
                    asked |= 1 << cpu;
                }
            }
        }
        if asked | others != 0 {
            h.request(asked | others);
        }
        if self.waiting_count == 0 {
            return;
        }
        self.answer(h);
        let own = self.cpu;
        for cpu in (0..self.shape.cpus).filter(|&cpu| cpu != own) {
            let by_hand = h.load(self.shape.cpu(cpu, BY_HAND));
            while self.uses_by_hand(h, cpu, by_hand)
                && h.load(self.shape.cpu(cpu, BY_HAND)) == by_hand
            {
                h.pause_for(cpu);
                self.answer(h);
            }
            let mut turns = 0;
            while asked >> cpu & 1 != 0
                && h.load(self.shape.cpu(cpu, FOLLOWED)) < self.waiting_for
                && h.load(self.shape.cpu(cpu, IN_USE)) != 0
                && !h.is_held(cpu, turns)
            {
                turns = turns.wrapping_add(1).max(1);
                h.pause_for(cpu);
                self.answer(h);
            }
        }
        self.waiting_count = 0;
    }

    /// [`Shadow::finish`] if there is nobody to wait for. Whether it is done.
    pub fn finish_alone<H: Hardware>(&mut self, h: &H) -> bool {
        if self.waiting_count == 0 {
            return true;
        }
        h.fence();
        let others = || (0..self.shape.cpus).filter(|&cpu| cpu != self.cpu);
        if others().any(|cpu| {
            h.load(self.shape.cpu(cpu, FOLLOWED)) < self.waiting_for && self.may_use(h, cpu)
        }) || others().any(|cpu| self.uses_by_hand(h, cpu, h.load(self.shape.cpu(cpu, BY_HAND))))
        {
            return false;
        }
        self.answer(h);
        self.waiting_count = 0;
        true
    }

    /// Whether vCPU `cpu`, whose [`BY_HAND`] was that, may be doing an access by a mapping that ARM's tables don't have any more. The
    /// device may take seconds to answer. Nobody has to wait for that if a walk now would lead to the same place: then the access is no
    /// other than one that begins now, and those may be under way when a `dsb` returns. This vCPU sees what its `TLBI`s are about, as that was
    /// stored before them.
    ///
    /// If the access has ended meanwhile, the answer is nothing to go by, and no matter: the word is another one then.
    fn uses_by_hand<H: Hardware>(&self, h: &H, cpu: usize, by_hand: u64) -> bool {
        let word = |n| h.load(self.shape.cpu(cpu, n));
        let is_still = |at| h.read(word(at)) == Some(word(at + 1));
        by_hand & 1 != 0
            && !(word(HAS_READ) == by_hand && (WAY..WAY + WAY_WORDS).step_by(2).all(is_still))
    }

    /// Waits until no other vCPU runs ARM code or does an access by hand to the ARM system's memory. One at a device, which may take seconds to
    /// answer, stores nothing there until it begins with something else, and before that it finds out that it is to stay out. The caller, who does neither, has stored before this what has
    /// each find out that it is to stay out: behind [`Shadow::wake`], and at the start of what [`Shadow::by_hand_with`] runs.
    ///
    /// Only for as long as `goes_on` says so. False if somebody was still there then.
    pub fn wait_until_alone<H: Hardware>(&self, h: &H, goes_on: impl Fn() -> bool) -> bool {
        h.fence();
        let others = || (0..self.shape.cpus).filter(|&cpu| cpu != self.cpu);
        let is_inside = |cpu: usize| h.load(self.shape.cpu(cpu, IN_USE)) != 0;
        let asked = others()
            .filter(|&cpu| is_inside(cpu))
            .fold(0, |asked, cpu| asked | 1u64 << cpu);
        if asked != 0 {
            h.request(asked);
        }
        for cpu in others() {
            let by_hand = h.load(self.shape.cpu(cpu, BY_HAND));
            while by_hand & 1 != 0
                && h.load(self.shape.cpu(cpu, ELSEWHERE)) != by_hand
                && h.load(self.shape.cpu(cpu, BY_HAND)) == by_hand
            {
                if !goes_on() {
                    return false;
                }
                h.pause_for(cpu);
            }
            let mut turns = 0;
            while asked >> cpu & 1 != 0 && is_inside(cpu) && !h.is_held(cpu, turns) {
                if !goes_on() {
                    return false;
                }
                turns = turns.wrapping_add(1).max(1);
                h.pause_for(cpu);
            }
        }
        true
    }

    /// Whether vCPU `cpu` may be using a mapping that this vCPU's unfinished `TLBI`s drop.
    fn may_use<H: Hardware>(&self, h: &H, cpu: usize) -> bool {
        let in_use = h.load(self.shape.cpu(cpu, IN_USE));
        if in_use == 0 {
            return false;
        }
        let Some(ops) = self.waiting.get(..self.waiting_count) else {
            return true;
        };
        let (root, asid) = ((in_use >> 16 & 0xffff_ffff) as usize, in_use as u16);
        let pool = self.shape.pool(cpu);
        ops.iter().any(|op| match *op {
            Op::All => true,
            Op::Space(of) => of == asid,
            Op::Range { asid: of, va, len } => {
                let Some((va, last)) = self.halves.within(va, len) else {
                    return false;
                };
                let root = if self.wide.is_some() && is_high(va) {
                    self.high_root
                } else {
                    root
                };
                let mut held = false;
                let here = of.is_none_or(|of| of == asid);
                let first = h.frame(pool);
                let view = View {
                    pool,
                    about: self.shape.about(cpu),
                    first,
                    frames: self.shape.frames,
                };
                view.visit(h, (root, TOP), 1, (va, last), &mut |_, entry, _| {
                    held |= here || entry & ARM_GLOBAL != 0;
                });
                held
            }
        })
    }

    /// Entry `number` of the log; `None` if it has been written over since.
    fn read_op<H: Hardware>(&self, h: &H, number: u64, head: u64) -> Option<Op> {
        if head - number > self.shape.log as u64 {
            return None;
        }
        let at = ENTRIES + number as usize % self.shape.log * LOG_WORDS;
        loop {
            let stamp = h.load(at);
            if stamp > number + 1 {
                return None;
            }
            if stamp == number + 1 {
                break;
            }
            // Its writer has taken the number and is about to write.
            h.pause();
        }
        let (kind, va, len) = (h.load(at + 1), h.load(at + 2), h.load(at + 3));
        if h.load(at) != number + 1 {
            return None;
        }
        let asid = (kind >> 16) as u16;
        Some(match kind & 3 {
            0 => Op::All,
            1 => Op::Space(asid),
            2 => Op::Range {
                asid: Some(asid),
                va,
                len,
            },
            _ => Op::Range {
                asid: None,
                va,
                len,
            },
        })
    }

    fn view<H: Hardware>(&self, h: &H) -> View {
        let pool = self.pool;
        View {
            pool,
            about: self.about,
            first: h.frame(pool),
            frames: self.shape.frames,
        }
    }

    /// Drops what `op` names from the tables and from the TLB.
    fn apply<H: Hardware>(&mut self, h: &H, op: &Op) {
        if let Op::Range {
            asid: Some(asid),
            va,
            len,
        } = *op
            && !is_high(va)
            && self.has_globals(va, len)
            && let Some(part) = self.halves.within(va, len)
        {
            self.apply_for_one(h, op, asid, part);
            return;
        }
        self.apply_low(h, self.now, op, true);
        // In the other sets too, but for what the TLB may still have of them.
        let only = match *op {
            Op::Range { va, .. } if is_high(va) => {
                self.apply_high(h, op);
                return;
            }
            Op::Range { va, len, .. } if self.has_globals(va, len) => None,
            Op::All => None,
            Op::Space(asid) => Some(asid),
            Op::Range { asid, .. } => asid,
        };
        if let Some(asid) = only {
            let now = self.now;
            for set in self.held(asid).filter(|&set| set != now) {
                let gone = self.apply_low(h, set, op, false);
                self.sets[set].stale |= gone;
            }
        } else {
            self.miss(*op);
        }
        self.apply_high(h, op);
    }

    /// The same for a range of the low half that one ASID is named for, and where there are global pages. Of the other sets only those
    /// go that [may have changed](origins).
    fn apply_for_one<H: Hardware>(&mut self, h: &H, op: &Op, asid: u16, part: (u64, u64)) {
        let now = self.now;
        for set in self.held(asid) {
            // The others there may be only as their ASIDs are alike.
            if self.sets[set].key.is_none_or(|key| key.asid != asid) {
                continue;
            }
            let gone = self.apply_low(h, set, op, set == now);
            self.sets[set].stale |= gone && set != now;
        }
        for (first, last) in self.origins.changed(h, &self.watch, part).iter() {
            let op = Op::Range {
                asid: Some(asid),
                va: first,
                len: last - first + 1,
            };
            self.apply_low(h, now, &op, true);
            self.miss(op);
        }
    }

    /// The other sets follow this as they are put to use.
    fn miss(&mut self, op: Op) {
        self.for_all[self.for_all_count as usize % RECENT] = op;
        self.for_all_count += 1;
    }

    /// The same for the high half, which all sets share.
    fn apply_high<H: Hardware>(&mut self, h: &H, op: &Op) {
        match *op {
            Op::All => self.drop_high(h),
            Op::Space(asid) => {
                if self.high_private == Some(asid) {
                    self.drop_high(h);
                }
            }
            Op::Range { asid, va, len } if is_high(va) => {
                let here = asid.is_none_or(|asid| self.high_private == Some(asid));
                self.drop_range(h, None, va, len, here, true);
            }
            Op::Range { .. } => (),
        }
    }

    /// The same for the low half of a set, which with `loaded` the CPU is using. Whether anything went.
    fn apply_low<H: Hardware>(&mut self, h: &H, set: usize, op: &Op, loaded: bool) -> bool {
        let Set {
            key: Some(key),
            frames,
            ..
        } = self.sets[set]
        else {
            return false;
        };
        match *op {
            Op::Space(asid) if asid != key.asid => false,
            Op::All | Op::Space(_) => {
                if frames == NONE {
                    return false;
                }
                self.empty(h, set);
                if loaded {
                    h.forget_space();
                }
                true
            }
            Op::Range { asid, va, len } if !is_high(va) => {
                let here = asid.is_none_or(|asid| asid == key.asid);
                (here || self.has_globals(va, len))
                    && self.drop_range(h, Some(set), va, len, here, loaded)
            }
            Op::Range { .. } => false,
        }
    }

    /// Drops the mappings that touch a range: all, or with `here` false those ARM calls global. `whose`: a set's in the low half, or
    /// `None` for those of the high one. `loaded`: the CPU is using them. If not, and anything went, whoever asks sees to it that the CPU
    /// forgets all of the set before it uses it again. Whether anything went.
    fn drop_range<H: Hardware>(
        &mut self,
        h: &H,
        whose: Option<usize>,
        va: u64,
        len: u64,
        here: bool,
        loaded: bool,
    ) -> bool {
        let Some(part) = self.halves.within(va, len) else {
            return false;
        };
        let goes = |entry, _| here || entry & ARM_GLOBAL != 0;
        let (view, root) = (self.view(h), (self.root(whose), TOP));
        view.drop_where(h, root, part, (loaded, self.spare(whose)), goes)
    }

    /// Maps what ARM's tables have at `va`, an address without a tag, for an access that faulted;
    /// or says what an ARM CPU does instead. `user`: the access is EL0's or like it. `pan`: EL1 may
    /// not touch what EL0 may.
    ///
    /// # Errors
    /// The fault that the access raises, or that the machine cannot go on.
    pub fn fill<H: Hardware>(
        &mut self,
        h: &H,
        regime: &Regime,
        va: u64,
        access: Access,
        user: bool,
        pan: bool,
    ) -> Result<Filled, Failed> {
        assert!(
            self.sets[self.now].key.is_some(),
            "no address space entered"
        );
        let since = regret::now();
        loop {
            if let Some(done) = self.try_fill(h, regime, (va, access), (user, pan), since)? {
                return Ok(done);
            }
        }
    }

    /// From now on each access to a page with one of these addresses is done by hand, in place of those that were said before: a debugger wants to
    /// hear of some. What is mapped of them in the tables in use goes, but nobody looks at those of other address spaces: so this is said again once
    /// another one is entered.
    ///
    /// The mapping that has such a page is by hand as a whole, as entries go together that a `TLBI` for one of them drops. So this is slow in large ones.
    pub fn keep_apart<H: Hardware>(
        &mut self,
        h: &H,
        addresses: impl IntoIterator<Item = RangeInclusive<u64>>,
    ) {
        let all: Vec<_> = addresses.into_iter().collect();
        for part in &all {
            let (first, last) = (*part.start(), *part.end());
            self.drop_range(h, self.whose(first), first, last - first + 1, true, true);
        }
        self.apart = (!all.is_empty()).then(|| Box::new(Apart(all)));
    }

    /// Whether [`Shadow::keep_apart`] has named any.
    #[must_use]
    pub fn has_apart(&self) -> bool {
        self.apart.is_some()
    }

    /// Whether an address of a mapping is on a page of x86's with one of them.
    #[cold]
    fn is_apart(&self, leaf: &Leaf) -> bool {
        let last = leaf.va | ((1 << leaf.bits) - 1);
        let mut apart = self.apart.iter().flat_map(|all| &all.0);
        apart.any(|part| *part.start() <= last && *part.end() >= leaf.va)
    }

    /// The same, but gives up if ARM's tables change under it. By itself, as code in the loop has all that no turn changes calculated before the
    /// first one: of a fault that is ARM's own that was a third.
    #[inline(never)]
    fn try_fill<H: Hardware>(
        &mut self,
        h: &H,
        regime: &Regime,
        (va, access): (u64, Access),
        (user, pan): (bool, bool),
        since: u64,
    ) -> Result<Option<Filled>, Failed> {
        let tables = Noted::new(h);
        let path = &mut self.paths[usize::from(is_high(va))];
        let mut walker = Walker::along(&tables, regime, path.as_ref(), va);
        let is_along = walker.is_along();
        let allowed = |leaf: Leaf| leaf.check(access, user, pan).map(|()| leaf);
        let leaf = walker.walk(va, user).and_then(allowed);
        if !is_along && let Some(new) = walker.path(va) {
            *path = Some(new);
        }
        let found = leaf
            .map_err(Failed::from)
            .and_then(|leaf| self.kind(h, regime, (va, user), leaf));
        let has_apart = self.has_apart();
        let found = match found {
            Ok(Found::Page(leaf)) if has_apart && self.is_apart(&largest_part(leaf, va)) => {
                Ok(Found::ByHand(leaf))
            }
            found => found,
        };
        if let Ok(Found::Page(leaf)) = found {
            let part = largest_part(leaf, va);
            let beside = if has_apart {
                Beside::default()
            } else {
                tables.beside(&part, regime.pa_bits)
            };
            self.map(h, &part, (va, access), walker.packed_last(), &beside)?;
            h.fence();
            // The page's entry and those of its neighbours: all of them stay, or none.
            if tables.is_same() && beside.is_same(h) {
                if !is_high(va)
                    && part.allows.global
                    && let Some(table) = last_table(&part, walker.packed_last())
                {
                    for entry in tables.within(table, 1 << part.bits) {
                        self.origins.give(va, table, entry);
                    }
                    for entry in beside.entries() {
                        self.origins.give(va, table, entry);
                    }
                }
                if user && self.wide.is_some() {
                    self.forget_kernels(h, va);
                }
                self.has_again((va, &part), since);
                return Ok(Some(Filled::Mapped));
            }
            let len = if beside.is_empty() {
                1 << part.bits
            } else {
                (TOGETHER as u64) << part.bits
            };
            self.drop_range(h, self.whose(va), part.va & !(len - 1), len, true, true);
            return Ok(None);
        }
        // Nobody waits for a walk, so a table may have been given up and used for something else
        // under it. Whoever has read what is new in it also finds that nothing leads to it now.
        if tables.is_same() {
            return Ok(match found? {
                Found::ByHand(leaf) => {
                    if self.wide.is_some() && user && self.clashes(h, va) {
                        return Ok(None);
                    }
                    if leaf.allows.device {
                        let new = tables.known(regime, va, user, leaf);
                        let old = core::mem::replace(&mut self.devices[device_at(va)], new);
                        let named = |pa| regret::hash(&[self.cpu as u64, pa]);
                        if let Some(old) = old.filter(|old| old.leaf.pa != leaf.pa) {
                            regret::thrown(Bound::Devices, named(old.leaf.pa));
                        }
                        regret::needed(Bound::Devices, named(leaf.pa)).took(since);
                    }
                    Some(Filled::ByHand(leaf))
                }
                Found::Page(_) => None,
            });
        }
        Ok(None)
    }

    /// What a page that ARM allows at `va` is for these tables.
    fn kind<H: Hardware>(
        &self,
        h: &H,
        regime: &Regime,
        (va, user): (u64, bool),
        leaf: Leaf,
    ) -> Result<Found, Failed> {
        if let Some(wide) = &self.wide {
            return Ok(self.kind_of_wide(h, wide, (va, user), leaf));
        }
        let closed = self.sets[self.now].closed;
        let kernel_only = closed && regime.on && !is_high(va) && !leaf.allows.user;
        let nothing_there = !regime.on && !h.is_memory(leaf.pa);
        let beyond = !is_high(va) && va >> HALF_BITS != 0;
        if is_device(h, &largest_part(leaf, va)) || kernel_only || nothing_there || beyond {
            return Ok(Found::ByHand(leaf));
        }
        let top = (va >> shift(TOP) & 511) as usize;
        if self.reserved.is_some_and(|(index, _)| index == top) {
            return Err(Failed::Reserved);
        }
        Ok(Found::Page(leaf))
    }

    /// The same in a wide machine.
    #[inline(never)]
    fn kind_of_wide<H: Hardware>(
        &self,
        h: &H,
        wide: &Wide,
        (va, user): (u64, bool),
        leaf: Leaf,
    ) -> Found {
        // EL1 has the pages of programs closed all the time, which PAN may not have.
        let is_closed = !user && leaf.allows.user;
        let by_hand = is_device(h, &largest_part(leaf, va))
            || is_closed
            || !wide.has(self.reserved, self.now, (va, user));
        if by_hand {
            Found::ByHand(leaf)
        } else {
            Found::Page(leaf)
        }
    }

    /// Runs `access`, which walks ARM's tables with [`walk`](crate::walk::walk) and then reads or writes ARM's memory at
    /// the physical address it found. No `dsb` for a mapping that it uses returns before it is done.
    /// It must not wait for another vCPU.
    pub fn by_hand<H: Hardware, T>(&mut self, h: &H, access: impl FnOnce(&H) -> T) -> T {
        self.by_hand_with(h, |_, h| access(h))
    }

    /// The same for an access that may write, to two pages at most. Before it does, it calls [`Shadow::writes`] for each.
    pub fn by_hand_with<H: Hardware, T>(
        &mut self,
        h: &H,
        access: impl FnOnce(&mut Shadow, &H) -> T,
    ) -> T {
        if !self.watch.has_room(watch::IN_ONE) {
            self.keep_again(h, false);
        }
        let word = self.shape.cpu(self.cpu, BY_HAND);
        let turn = h.load(word);
        h.store(word, turn + 1);
        h.fence();
        let result = access(self, h);
        h.store(word, turn + 2);
        result
    }

    /// What `look` finds in ARM's tables, and at the addresses they lead to if it only reads there. No `dsb` waits for it: all
    /// that it read was so at some time since it began, and need not be so any more. It may run a few times.
    pub fn look<H: Hardware, T>(&mut self, h: &H, mut look: impl FnMut(&H) -> T) -> T {
        for _ in 0..LOOKS {
            // This load is before all of `look`'s, and those are before the next one: x86 keeps them so, and here the compiler does. A
            // `TLBI` adds to the word before its `dsb`, with a full barrier.
            let begun = h.load(HEAD);
            let found = look(h);
            fence(Ordering::Acquire);
            if h.load(HEAD) == begun {
                return found;
            }
        }
        self.by_hand(h, look)
    }

    /// Whether [`Shadow::device`] may know the page at `va`, an address without a tag. It is quick to say.
    pub fn has_device(&self, va: u64) -> bool {
        self.devices[device_at(va)].is_some_and(|known| known.has(va))
    }

    /// The mapping of `va` for a read or a write that [`Shadow::by_hand_with`] runs, if that is a device's page which
    /// [`Shadow::fill`] has met, a walk now would end there as it did then, and the access is allowed. `None` says nothing at all.
    ///
    /// Until the access is over, a `dsb` waits for it only if the mapping has changed, and whoever is to be [alone](Shadow::wait_until_alone)
    /// doesn't, if the page is none of the ARM system's memory. So it is all that is accessed: nothing walks ARM's tables behind this, and no
    /// instruction's store goes to that memory.
    pub fn device<H: Hardware>(
        &self,
        h: &H,
        regime: &Regime,
        va: u64,
        (write, user, pan): (bool, bool, bool),
    ) -> Option<&Leaf> {
        let known = self.devices[device_at(va)].as_ref()?;
        let leaf = known.leaf(h, regime, va, (write, user, pan))?;
        let word = |n| self.shape.cpu(self.cpu, n);
        for (at, (place, entry)) in (WAY..).step_by(2).zip(known.way()) {
            h.store(word(at), place);
            h.store(word(at + 1), entry);
        }
        let by_hand = h.load(word(BY_HAND));
        h.store(word(HAS_READ), by_hand);
        // A program may call its memory a device's. What a device writes to memory in the middle of this, one of the VMM's or the monitor's own, is
        // a device's store: a pair of exclusives doesn't hear of those, whenever they are.
        if !h.is_memory(leaf.at(va)) {
            h.store(word(ELSEWHERE), by_hand);
        }
        Some(leaf)
    }

    /// Whose tables have an address, of those in use: a set's, or `None` for the high half's.
    fn whose(&self, va: u64) -> Option<usize> {
        (!is_high(va)).then_some(self.now)
    }

    fn root(&self, whose: Option<usize>) -> usize {
        whose.map_or(self.high_root, |set| self.sets[set].root)
    }

    fn root_of(&self, va: u64) -> usize {
        self.root(self.whose(va))
    }

    /// The first of their [spare](Set::spare) frames.
    fn spare(&mut self, whose: Option<usize>) -> &mut u64 {
        match whose {
            Some(set) => &mut self.sets[set].spare,
            None => &mut self.high_spare,
        }
    }

    /// These tables, linked as the spare ones, are spare from now on: the CPU has forgotten them.
    fn hand_over<H: Hardware>(&mut self, h: &H, whose: Option<usize>, mut lost: u64) {
        while lost != NONE {
            let next = self.about(lost as usize, SEEN);
            let after = h.load(next);
            h.store(next, core::mem::replace(self.spare(whose), lost));
            lost = after;
        }
    }

    /// Writes the entries of one ARM mapping, or of the part of it that one x86 page covers where
    /// it is a run of entries, for an access to `va`. `of`: ARM's table of the last level that says so, as
    /// [`LastTable::packed`] gives it, or 0.
    #[inline(never)]
    fn map<H: Hardware>(
        &mut self,
        h: &H,
        leaf: &Leaf,
        (va, access): (u64, Access),
        of: u64,
        beside: &Beside,
    ) -> Result<(), Failed> {
        let high = is_high(leaf.va);
        let own = if leaf.bits >= LARGE_BITS {
            LARGE_BITS
        } else {
            PAGE_BITS
        };
        let level = if own == LARGE_BITS { 2 } else { 1 };
        let table = loop {
            match self.table(h, leaf.va, level) {
                Ok(table) => break table,
                Err(NoFrame) => self.make_room(h)?,
            }
        };
        // Only now: making room may have emptied the high half, and with it this.
        if high && !leaf.allows.global {
            let asid = self.sets[self.now].key.map_or(0, |k| k.asid);
            self.high_private = Some(asid);
        }
        self.sets[self.now].kernels |= !high && !leaf.allows.user;
        if !high && leaf.allows.global {
            // Pages beside it may come with it.
            self.of_sets[self.now]
                .had
                .add(leaf.va, leaf.bits + TOGETHER.ilog2());
            for piece in pieces((leaf.va, leaf.va + ((1 << leaf.bits) - 1))) {
                self.globals[piece / 64] |= 1 << (piece % 64);
            }
            // A page of 16 KiB has an ARM table for each of the pieces. Anything larger may be in several of them.
            let table = last_table(leaf, of);
            for va in (leaf.va..leaf.va + (1 << leaf.bits)).step_by(1 << PIECE_BITS) {
                self.origins.add(h, &self.watch, va, table);
            }
        }
        let first = (leaf.va >> own & 511) as usize;
        // A part of a larger mapping, which the ARM system has replaced and not told yet. Its `TLBI`
        // may name any address of the larger one, so what is left must not lose touch with this.
        let old = h.load(self.word(table, first));
        if old & PRESENT != 0 && part_of(old) > leaf.bits {
            self.drop_range(h, self.whose(leaf.va), leaf.va, 1, true, true);
        }
        let mut has_copy = false;
        let owner = if high { self.shape.sets } else { self.now };
        if own == PAGE_BITS {
            let seen = self.about(table, SEEN);
            // One that says 0 is told of nothing that no table of the last level leads to (`of` is 0 then). ARM has no block as small as
            // this, so that comes with the MMU off alone, and then no place counts as known.
            if h.load(seen) != of {
                h.store(seen, 0);
                if high {
                    self.places.doubt(leaf.va, of);
                } else {
                    self.of_sets[self.now].parts.doubt(leaf.va, of);
                }
            }
            has_copy = self.copies.filled(owner, (leaf.va, leaf.bits));
        } else if !high {
            self.of_sets[self.now].parts.give_up(leaf.va);
        } else if old & PRESENT == 0 {
            self.places.add_block();
        }
        if !self.watch.has_room(1) {
            self.keep_again(h, false);
        }
        // All that is mapped at once lies in the same 2 MiB, if it is less.
        let all = first..first + (1 << (leaf.bits - own));
        let pa = h.guest_physical(leaf.pa);
        let watched = match own {
            _ if !leaf.allows.write => 0,
            LARGE_BITS => self.watch.among_blocks(h, pa, all.len()),
            _ => self.watch.among(h, pa, all.len()),
        };
        // One mapping's entries differ in their addresses alone.
        let value = value(h, leaf, leaf.va, own);
        if watched == 0 && self.put_all(h, table, all.clone(), value) {
            // If nothing is at the pages beside it either, they are spared a fault of their own.
            for (va, pa) in beside.pages() {
                let pa = h.guest_physical(pa);
                if leaf.allows.write && self.watch.among(h, pa, all.len()) != 0 {
                    continue;
                }
                let first = (va >> own & 511) as usize;
                let beside = first..first + all.len();
                if self.put_all(h, table, beside, value & !ADDRESS | pa) && has_copy {
                    // By the same piece of ARM's.
                    self.copies.filled(owner, (va, leaf.bits));
                }
            }
            return Ok(());
        }
        self.replace(h, leaf, (va, access), (table, all, own), (value, watched));
        Ok(())
    }

    /// What [`Shadow::map`] does where something is there already, or a page is watched: writes the entries `all` of a table one by one, each of
    /// `1 << own` bytes, `value` the first. `watched`: which may be
    /// of pages that are, from the lowest bit on and from there again.
    #[inline(never)]
    fn replace<H: Hardware>(
        &mut self,
        h: &H,
        leaf: &Leaf,
        (va, access): (u64, Access),
        (table, all, own): (usize, Range<usize>, u32),
        (value, watched): (u64, u64),
    ) {
        let (high, first) = (is_high(leaf.va), all.start);
        let of_part = |n: usize| (n as u64) << own;
        // `lost`: the tables that these entries take the place of, linked as the spare ones.
        let (mut replaced, mut lost) = (0, NONE);
        for n in 0..all.len() {
            let old = h.load(self.word(table, first + n));
            let at = leaf.va + of_part(n);
            let mut new = value + of_part(n);
            if old & SPLIT != 0 || watched.rotate_right(n as u32) & 1 != 0 {
                match self.in_place_of(h, (old, new), (at, own), (va, access)) {
                    Some(held) => new = held,
                    None => continue,
                }
            }
            self.put(h, table, first + n, new);
            // An entry with other rights, or a table of smaller pages, may be in the TLB.
            if old & PRESENT != 0 {
                if own == LARGE_BITS && old & LARGE == 0 {
                    self.view(h).link(h, &mut lost, old);
                }
                replaced += 1;
                if replaced <= MANY {
                    h.forget(at);
                }
            }
        }
        if replaced > MANY || lost != NONE {
            if high {
                h.forget_all()
            } else {
                h.forget_space()
            }
        }
        // Not before: another block that was split above would have got one that the CPU still finds for these addresses.
        self.hand_over(h, self.whose(va), lost);
    }

    /// What takes the place of the entry `old`, that of a split page or one for a page that may be watched, where ARM's table says `new`. It is for `at`
    /// and `1 << own` bytes, and the access is to `va`. `None`: what is there stays.
    #[inline(never)]
    fn in_place_of<H: Hardware>(
        &mut self,
        h: &H,
        (old, new): (u64, u64),
        (at, own): (u64, u32),
        (va, access): (u64, Access),
    ) -> Option<u64> {
        let is_split = old & SPLIT != 0 && self.view(h).allowed(h, old) == new;
        let is_watched = new & WRITE != 0 && self.watch.is_wanted(h, new);
        if !is_split && !is_watched {
            return Some(new);
        }
        let touched = (va ^ at) >> own == 0;
        let held = if touched && access == Access::Write {
            self.open(h, (old, new), va)
        } else if is_split || self.view(h).allowed(h, old) == new {
            // It may be one that writes, and is listed.
            old
        } else {
            watch::withheld(new)
        };
        if held != old {
            return Some(held);
        }
        // It stays, with its table if it is split, and the page is as it is to be.
        if touched {
            h.forget(va);
        }
        None
    }

    /// The table of `level` that covers `va` in the tables in use, made with those above it.
    fn table<H: Hardware>(&mut self, h: &H, va: u64, level: u32) -> Result<usize, NoFrame> {
        let first = self.physical(h, 0);
        let mut table = self.root_of(va);
        for at in (level + 1..=TOP).rev() {
            let index = (va >> shift(at) & 511) as usize;
            let entry = h.load(self.word(table, index));
            table = if entry & PRESENT != 0 && entry & (LARGE | SPLIT) == 0 {
                (((entry & ADDRESS) - first) >> PAGE_BITS) as usize
            } else {
                self.make_table(h, va, (table, index, at), entry)?
            };
        }
        Ok(table)
    }

    /// Makes the table that the entry `index` of `table` is to lead to for `va`. That one is of the level `at`, and its entry says `entry` now.
    #[inline(never)]
    fn make_table<H: Hardware>(
        &mut self,
        h: &H,
        va: u64,
        (table, index, at): (usize, usize, u32),
        entry: u64,
    ) -> Result<usize, NoFrame> {
        let high = is_high(va);
        if entry & PRESENT != 0 {
            // Smaller pages where a large one was: the ARM system has changed its tables and
            // not told yet. The large one goes, with all it was a part of.
            let page = va & !((1 << LARGE_BITS) - 1);
            self.drop_range(h, self.whose(va), page, 1 << LARGE_BITS, true, true);
        }
        let new = self.take_for(h, high)?;
        if at == 2 {
            if high {
                self.places.add_table(va);
            } else {
                self.of_sets[self.now].parts.add_table(va);
            }
        }
        let value = self.physical(h, new) | PRESENT | WRITE | USER | USED;
        self.put(h, table, index, value);
        if at == TOP && self.wide.is_some() {
            self.put_top(h, va, value);
        } else if high && at == TOP {
            // The root in use has the high half's entries copied.
            self.put(h, self.sets[self.now].root, index, value);
            self.high_time += 1;
            self.sets[self.now].high = self.high_time;
        }
        Ok(new)
    }
}

/// A vCPU's frames, for reading its tables, by itself or by another. Another may read a frame that
/// is given back and taken again meanwhile, and sees some entry of now or then: both say no more
/// than that the vCPU may use a mapping, or that it was in the monitor and did not.
struct View {
    pool: usize,
    about: usize,
    first: u64,
    frames: usize,
}

impl View {
    /// What ARM lets be done by an entry, as if nothing were [`watch::WITHHELD`] and no page [`SPLIT`].
    fn allowed<H: Hardware>(&self, h: &H, entry: u64) -> u64 {
        if entry & SPLIT == 0 {
            return watch::allowed(entry);
        }
        let first = h.load(self.pool + self.next(entry) * WORDS);
        watch::allowed(first) | LARGE
    }

    /// The frame of the table that an entry leads to.
    fn next(&self, entry: u64) -> usize {
        ((entry & ADDRESS).wrapping_sub(self.first) >> PAGE_BITS) as usize
    }

    /// Puts the table that an entry led to before others that nothing leads to.
    fn link<H: Hardware>(&self, h: &H, others: &mut u64, entry: u64) {
        let table = self.next(entry);
        h.store(self.about + ABOUT * table + SEEN, *others);
        *others = table as u64;
    }

    /// Whether an entry of ours for `at` is as this word of ARM's table says, `place` being its number there. What is there by now is no matter: whoever
    /// asks goes on by the word.
    fn is_right<H: Hardware>(
        &self,
        h: &H,
        walker: &Walker<'_, H>,
        (of, place, arm): (&LastTable, u16, u64),
        (entry, at): (u64, u64),
    ) -> bool {
        let word = One {
            tables: h,
            at: of.place(place),
            says: arm,
        };
        now(h, &mut walker.through(&word))(at, PAGE_BITS) == Some(self.allowed(h, entry))
    }

    /// [`View::is_same`] for the 2 MiB at `start`, by ARM's table `of` and the [copy](copies) of its 4 KiB, which has all that is found out here.
    fn is_as_copied<H: Hardware>(
        &self,
        h: &H,
        walker: &Walker<'_, H>,
        (table, start): (usize, u64),
        (of, copy): (&LastTable, &mut [u64]),
    ) -> bool {
        let index = |va: u64| (va >> PAGE_BITS) as usize % PAGES;
        let filled = h.load(self.about + ABOUT * table + FILLED);
        // As in `is_same`.
        let mut kinds = (0, 0);
        let mut before = u16::MAX;
        for line in ones(filled) {
            // Up to four of ours are for one of ARM's.
            let first = of.index(start | ((line * LINE) as u64) << PAGE_BITS) & !7;
            if first == before {
                continue;
            }
            before = first;
            let Some(arms) = of.line(h, first) else {
                return false;
            };
            let known = &mut copy[usize::from(first) % WORDS..][..LINE];
            for n in copies::others(&arms, known) {
                let (arm, place) = (arms[n], first + n as u16);
                let at = *of.page(place).start();
                let index = index(at);
                if filled >> (index / LINE) & 1 != 0 {
                    let entry = h.load(self.pool + table * WORDS + index);
                    let kind = (entry & !ADDRESS, arm & !ARM_ADDRESS);
                    let is_known =
                        kind == kinds && entry & ADDRESS == h.guest_physical(arm & ARM_ADDRESS);
                    if entry & PRESENT != 0 && !is_known {
                        if !self.is_right(h, walker, (of, place, arm), (entry, at)) {
                            return false;
                        }
                        // Also of one of a run: whether it counts as one is said by its address and ARM's, which are compared.
                        kinds = kind;
                    }
                }
                known[n] = arm;
            }
        }
        true
    }

    /// Whether the entries of a table of the last level that touch a range, of its own addresses, are what ARM's
    /// tables say now. False also where that takes a closer look.
    fn is_same<H: Hardware>(
        &self,
        h: &H,
        walker: &mut Walker<'_, H>,
        table: usize,
        (va, last): (u64, u64),
    ) -> bool {
        let Some(of) = walker.last_table(va, false) else {
            return false;
        };
        // The entries for one page of ARM's lie side by side: a fill makes them all, and they go together. So the first
        // says it for all.
        let step = 1 << (of.page_bits() - PAGE_BITS);
        let index = |va: u64| (va >> PAGE_BITS) as usize % PAGES;
        let lines = !0 << (index(va) / LINE) & !0 >> (63 - index(last) / LINE);
        let start = va & !((1 << LARGE_BITS) - 1);
        // What is not the address in an entry and in ARM's, in the last pair that was looked at closely. The next ones
        // are most often of the same kind.
        let mut kinds = (0, 0);
        for line in ones(h.load(self.about + ABOUT * table + FILLED) & lines) {
            let end = (line + 1) * LINE;
            let mut next = (line * LINE + step - 1) & !(step - 1);
            // Which of them are there is as good as by chance, so the CPU isn't made to guess it.
            while next < end {
                let index = next;
                next += step;
                let entry = h.load(self.pool + table * WORDS + index);
                let at = start | (index as u64) << PAGE_BITS;
                let Some(arm) = of.entry(h, of.index(at)) else {
                    return false;
                };
                let kind = (entry & !ADDRESS, arm & !ARM_ADDRESS);
                let other = (kind.0 ^ kinds.0)
                    | (kind.1 ^ kinds.1)
                    | (entry & ADDRESS ^ h.guest_physical(arm & ARM_ADDRESS));
                if other & (entry & PRESENT).wrapping_neg() == 0 {
                    continue;
                }
                if !self.is_right(h, walker, (&of, of.index(at), arm), (entry, at)) {
                    return false;
                }
                // How large one of a run counts as is not said by its kind.
                if arm >> 52 & 1 == 0 {
                    kinds = kind;
                }
            }
        }
        true
    }

    /// Drops the mappings between two addresses of which `goes` says so by an entry and its address, from `table`, one
    /// of some level, and those below. `loaded`: the CPU is using these tables. If a block had a table, that is `spare` then. Whether
    /// anything went.
    fn drop_where<H: Hardware>(
        &self,
        h: &H,
        table: (usize, u32),
        part: (u64, u64),
        (loaded, spare): (bool, &mut u64),
        mut goes: impl FnMut(u64, u64) -> bool,
    ) -> bool {
        let mut count = 0;
        let mut drop = |h: &H, (word, at): (usize, u64), table: Option<u64>| {
            h.store(word, 0);
            count += 1;
            if let Some(entry) = table {
                // The TLB has its pages one by one.
                count += MANY;
                // Nobody makes a table before the CPU has forgotten this one, below or as the set is put to use.
                self.link(h, spare, entry);
            }
            if loaded && count <= MANY {
                h.forget(at);
            }
        };
        self.visit(h, table, 1, part, &mut |word, entry, at| {
            if !goes(entry, at) {
                return;
            }
            let own = size(entry);
            // An ARM mapping larger than the entry goes as a whole: its entries lie side by side,
            // as a fill makes them all, within one table.
            let index = at >> own & 511;
            let run = 1u64 << (part_of(entry).max(own) - own);
            let start = index & !(run - 1);
            for other in start..start + run {
                let word = word - index as usize + other as usize;
                let entry = h.load(word);
                if entry & PRESENT != 0 {
                    let at = at.wrapping_sub(index << own).wrapping_add(other << own);
                    let is_table = own == LARGE_BITS && entry & LARGE == 0;
                    drop(h, (word, at), is_table.then_some(entry));
                }
            }
        });
        if loaded && count > MANY {
            if is_high(part.0) {
                h.forget_all()
            } else {
                h.forget_space()
            }
        }
        count > 0
    }

    /// Calls `with` for each entry that touches a range: its word, its value and its first address. It goes through
    /// `table`, one of some level, and those below it down to the level `to`, but no further than to an entry for a
    /// page. One that is [`SPLIT`] counts as a page, but for `to` 0, which goes on to all there are. `with` may clear entries.
    fn visit<H: Hardware>(
        &self,
        h: &H,
        (table, level): (usize, u32),
        to: u32,
        (va, last): (u64, u64),
        with: &mut impl FnMut(usize, u64, u64),
    ) {
        if table >= self.frames {
            return;
        }
        let shift = shift(level);
        let index = |va: u64| (va >> shift) as usize % WORDS;
        let (first, end) = (index(va), index(last) + 1);
        let start = va >> shift >> 9 << 9 << shift;
        let lines: u64 = !0 << (first / LINE) & !0 >> (63 - (end - 1) / LINE);
        // A line without entries is 0, so a single one is read itself, not first what says whether it has some: both are in no cache
        // mostly, and a `TLBI` is for one page mostly.
        let mut filled = if lines.is_power_of_two() {
            lines
        } else {
            h.load(self.about + ABOUT * table + FILLED) & lines
        };
        while filled != 0 {
            let line = filled.trailing_zeros() as usize * LINE;
            filled &= filled - 1;
            for index in line.max(first)..(line + LINE).min(end) {
                let word = self.pool + table * WORDS + index;
                let entry = h.load(word);
                if entry & PRESENT == 0 {
                    continue;
                }
                let at = start | (index as u64) << shift;
                if level == to.max(1) || entry & LARGE != 0 || entry & SPLIT != 0 && to != 0 {
                    with(word, entry, at);
                } else {
                    let part = (at.max(va), (at | ((1 << shift) - 1)).min(last));
                    self.visit(h, (self.next(entry), level - 1), to, part, with);
                }
            }
        }
    }
}
