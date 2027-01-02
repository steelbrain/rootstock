//! The ARM system on the machine: its page tables, what it does to them, and what it may count on.
//!
//! It keeps ARM's rules and no more. A page is only free, or without a right, once a `dsb` after the
//! `TLBI` has returned, on any CPU that began the `TLBI` when the change to the tables was there to
//! see. From then on no access may reach the page, or use the right. Each access says for which
//! address, in which address space, it was made, so one that lands in another's page is seen too.
//!
//! # What a kernel owes, and what this one does
//!
//! The names are those of the rules in Arm's manual, DDI 0487 J.a, chapters D8.13 and D8.14, but for
//! the few that name another place. [`Guest::suffice`] holds each `TLBI` of a change against them, so
//! a kernel that announces less ends the run. One that announces more would hide faults.
//!
//! | a change | what ARM asks for | here |
//! |---|---|---|
//! | An entry that gave no translation, or had no access flag, gives one | nothing: such an entry is in no TLB (IWZCBG) | no `TLBI` |
//! | A page goes, or loses a right | a `TLBI` for it (RGPPYH): by address and ASID, by address, for the ASID, or for all. A global page goes by any ASID that is named with its address (RVMSWQ), but not by the ASID alone (RFKSVM) | any of these |
//! | A page gains a right | a `TLBI`, or the CPU may go on with the fault | none: the program looks again at the fault, as kernels do |
//! | The memory's type changes, or the address where others see both | an invalid entry in between, with a `dsb`, the `TLBI`, and a `dsb` (RWHZWS, RDDMVT) | the same |
//! | One of a run of 128 | the run is one mapping, all of whose entries are alike (RSKQHL), so invalid entries in between for all of it | the same, or the new rights at once |
//! | A run goes | a `TLBI` for each of the 128 pages, as each may be in a TLB for itself (IJQPNP, IVNXYF) | the same |
//! | A block goes | any address in it, however many entries of the TLB it is in (RLGSCG, RLQLSD) | one page of it, or all |
//! | A block becomes a table with the same addresses, or a table a block | at once from support level 2 on (RKFLJB). A CPU that has the block still may use it | the same, with a `TLBI` or without. What is changed after that has its own |
//! | A table for a block, or a block for a table, with other addresses | an invalid entry in between (RWHZWS) | the same, or at once |
//! | An entry above the last level leads elsewhere, or nowhere | what leads to a table is never global (RCHVGJ), and goes only for the ASID that is named (RVMSWQ, RLGSCG, register page `TLBI VAE1IS`): one `TLBI` for the ASID of each program that went that way, or for all, over all that the table was for. `VALE1` and `VAALE1` leave it (RDRCZZ, RJXKNN) | the same |
//! | Its rights for the whole table (`APTable`) change, either way | an invalid entry in between, and a `TLBI` for all levels (IYQWJF). `UXNTable` and `PXNTable` are alike (IZGSNV), but nothing is run here | the same, or at once |
//! | A program goes from one table of global pages to another, or a CPU from a program with one to a program with the other | a `TLBI` for these pages on that CPU, as a global page is for every ASID (chapter D8.13) | the same, or none |
//! | A program gets another root under the same ASID, or another program gets its ASID and root | a `TLBI` for the ASID (chapter D8.13.3) before the first CPU goes there, and before the old root is something else. As long as nobody goes there, none | the same |
//! | A page of tables is one of another level | what the `TLBI` for the entry that led there says, and its `dsb` | the same |
//!
//! # Where this asks for more than ARM does
//!
//! A kernel may rely on what all CPUs do, so where the monitor follows without a cost, it has to:
//!
//! - *Rights of a run, or behind a link, change at once.* ARM lets a CPU use either until the `TLBI`
//!   is done, and so do we; after it only the new ones. No cost: what is dropped is the same.
//! - *A block and a table with other addresses at once.* A CPU could find both. When an entry is
//!   filled, the monitor compares the size of the one that is there, a load that it does anyway; two
//!   that differ are rare.
//! - *Spaces with one ASID and other tables, and global pages that differ between programs, with no
//!   `TLBI` at a switch.* macOS keeps itself off a program's memory in the first way, and does a
//!   `TLBI` over all libraries at most switches. No cost: the monitor keeps its tables by ASID and
//!   root, and walks ARM's for each.
//!
//! In one place the monitor does more than it has to: a `TLBI` for one page of a run of 128 drops all
//! of it, as the run is one large page of an x86 CPU. A kernel that changes one page has to undo the
//! whole run first (RSKQHL), so it is no more to fill again than what has changed.
use crate::x86::{Pending, Random, World};
use mmu::{Access, Fault, Key, Leaf, Op, Regime, Registers, Tables, walk};
use std::collections::{BTreeMap, HashMap, VecDeque};

const PAGE: u64 = 0x4000;
const TABLES: u64 = 0x1000_0000;
const TABLES_END: u64 = TABLES + 64 * PAGE;
pub(crate) const PAGES_OF_TABLES: usize = 1024;
/// Room for a table that [`Guest`] leaves alone. There is no other: a walk that leads out of these
/// tables ends in an external abort.
pub(crate) const SPARE_TABLE: u64 = TABLES_END - PAGE;
/// Room for one more, by itself in the next 2 MiB.
pub(crate) const LONELY_TABLE: u64 = TABLES + (2 << 20) + 9 * PAGE;
const PAGE_BITS: u32 = 14;
/// 128 pages that say of themselves that they are one mapping.
const RUN_BITS: u32 = 21;
const BLOCK_BITS: u32 = 25;
/// What a table of level 2 is for.
const NEAR_BITS: u32 = 36;
/// Where all programs have the libraries' pages.
pub(crate) const LIBRARY: u64 = 3 << BLOCK_BITS;
/// Where programs have pages far from the others. In [`Layout::CLASHING`](el1::wide::Layout::CLASHING) x86 has these at the same addresses as the kernel's window to
/// the single pages of the tables.
pub(crate) const FAR: u64 = FAR_INDEX << NEAR_BITS | 4 << BLOCK_BITS;
const FAR_INDEX: u64 = 46 << 3 | 2;
/// Of an entry that leads to a table: EL0 may touch nothing behind it, nobody may write there.
const NO_USER: u64 = 1 << 61;
const READ_ONLY: u64 = 1 << 62;
const PA_BITS: u32 = 38;
/// How far from its ARM physical address the machine has memory.
pub(crate) const MEMORY_MOVED: u64 = 1 << 38;
pub(crate) const MEMORY_ENDS: u64 = 0x10_0000_0000;

/// A word of ARM's page tables, if there is memory.
pub(crate) fn read(tables: &HashMap<u64, u64>, at: u64) -> Option<u64> {
    let is_table = (TABLES..TABLES_END).contains(&at);
    (is_table || (LONELY_TABLE..LONELY_TABLE + PAGE).contains(&at))
        .then(|| tables.get(&at).copied().unwrap_or(0))
}

/// Which 4 KiB of the tables, and of what is behind them up to 4 MiB, are at an ARM physical address.
pub(crate) fn page_of_tables(at: u64) -> Option<usize> {
    let page = at.checked_sub(TABLES)? >> 12;
    (page < PAGES_OF_TABLES as u64).then_some(page as usize)
}

/// Where the kernel has all tables: as one block, page by page, and in the low half of each program that has one.
pub(crate) const TABLES_AT: u64 = TABLES;
pub(crate) const WINDOWS: [u64; 3] = [
    !0 << 47 | 10 << 36 | 3 << BLOCK_BITS,
    !0 << 47 | 10 << 36 | 4 << BLOCK_BITS,
    2 << BLOCK_BITS,
];

/// The tables as one CPU sees them in one moment.
struct Seen<'a>(&'a HashMap<u64, u64>, &'a VecDeque<Pending>);
impl Tables for Seen<'_> {
    fn read(&self, at: u64) -> Option<u64> {
        let own = self.1.iter().rev().filter_map(|p| match p {
            Pending::Table(to, value) if *to == at => Some(*value),
            _ => None,
        });
        own.chain(read(self.0, at)).next()
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Space {
    pub(crate) key: Key,
    pub(crate) regime: Regime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// A table of pages.
    Pages,
    /// One block of 32 MiB: which page.
    Block(usize),
    /// A table of pages in place of a block, for some parts of the same page.
    Split(usize),
    /// No entry leads here, and the tables may have been used for something else.
    Nothing,
}

/// The 32 MiB that one table of pages maps.
#[derive(Debug)]
struct Region {
    va: u64,
    /// The address spaces that have it.
    spaces: Vec<usize>,
    asids: Vec<u16>,
    global: bool,
    /// The entries that lead to it. For libraries one for each of `spaces`, in the same order.
    links: Vec<u64>,
    /// For each of the spaces the rights that its link takes away.
    limits: Vec<u64>,
    /// What they hold, leading to pages.
    link: u64,
    /// The entry of a middle table that belongs to this region alone: it is used again with the rest.
    middle: Option<(u64, u64)>,
    blocks: bool,
    state: State,
    busy: bool,
}

/// An address space with a low half: its tables there, and what they lead to.
#[derive(Debug)]
struct Program {
    space: usize,
    /// Its table of level 2 for the first 64 GiB.
    near: u64,
    /// The regions that are its own: one behind that table, one far from it.
    own: [usize; 2],
    /// Which of the libraries it has.
    library: Option<usize>,
    busy: bool,
    /// No CPU may come in.
    closed: bool,
    /// Nobody runs it any more, and no `TLBI` has said so. Its tables still lead to a library that has forgotten it.
    retired: bool,
}

/// A place for a page, or for a run of them.
#[derive(Debug)]
struct Slot {
    region: usize,
    va: u64,
    bits: u32,
    entry: u64,
    page: Option<usize>,
    busy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rights {
    /// The access flag.
    flag: bool,
    user: bool,
    write: bool,
}

/// Where a device's memory is plain memory too: in every second 256 KiB.
pub(crate) fn is_plain(pa: u64, len: u64) -> bool {
    pa >> 18 & 1 == 1 && pa >> 18 == (pa + len - 1) >> 18
}

/// Physical memory of one size, and what the ARM system may count on for it.
#[derive(Debug)]
struct Page {
    pa: u64,
    bits: u32,
    /// The region and address it is for. `None`: it is free.
    holder: Option<(usize, u64)>,
    rights: Rights,
    device: bool,
    /// Parts of a block that were taken away while a table was in its place: their addresses and sizes.
    gone: Vec<(u64, u32)>,
}

/// An access, when it takes effect.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Use {
    pub(crate) space: usize,
    pub(crate) va: u64,
    /// ARM's physical address.
    pub(crate) pa: u64,
    pub(crate) write: bool,
    pub(crate) user: bool,
    pub(crate) by_hand: bool,
}

/// What a `TLBI` has to drop.
#[derive(Clone, Copy, Debug)]
enum Target {
    Mapping {
        region: usize,
        va: u64,
        bits: u32,
    },
    /// What one program's entry above the last level led to. `global`: pages of a library are among it.
    Upper {
        space: usize,
        va: u64,
        bits: u32,
        global: bool,
    },
    Space(u16),
}

#[derive(Clone, Debug)]
enum After {
    Free(usize),
    Rights(usize, Rights),
    SlotEmpty(usize),
    SlotReady(usize),
    RegionReady(usize),
    /// The region leads nowhere; its tables are used for something else first.
    Reuse(usize),
    /// A page comes back with these rights, as a device's or not.
    Make(usize, usize, Rights, bool),
    /// A part of a block is gone.
    Part(usize, (u64, u32)),
    /// A program no longer has this library.
    Left(usize, usize),
    /// Its link takes these rights away. `true`: it is written only now.
    Limits(usize, usize, u64, bool),
    /// A page of tables may be one of any level.
    Table(u64),
    ProgramReady(usize),
}

/// Something taken away, until a `dsb` says that it is gone.
#[derive(Clone, Debug)]
struct Change {
    target: Target,
    /// An entry above the last level led to a table before, and does no more, or to another one.
    table: bool,
    after: Vec<After>,
    seen: bool,
    done: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Release {
    Slot(usize),
    Region(usize),
    Change(usize),
    /// Of a space.
    Program(usize),
    Table(u64),
    /// A vCPU's first or second own page is at another place, or it has moved it itself.
    Own(usize, usize, Option<u64>),
}

/// Who may change the entry for a vCPU's own page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Move {
    Anybody,
    /// Somebody is at it.
    Busy,
    /// Another vCPU has moved it there. The one whose page it is may count on that after a `TLBI` for itself alone.
    Told(u64),
}

/// An access that `fill` is asked about, and each right answer since it began.
#[derive(Debug)]
pub(crate) struct Question {
    pub(crate) regime: Regime,
    pub(crate) va: u64,
    pub(crate) access: Access,
    pub(crate) user: bool,
    pub(crate) pan: bool,
    pub(crate) answers: Vec<Result<Leaf, Fault>>,
}

/// How often what the test is about has happened.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Counts {
    pub(crate) loads: u64,
    pub(crate) stores: u64,
    pub(crate) by_hand: u64,
    /// To devices, by walks that had been done before.
    pub(crate) known: u64,
    pub(crate) faults: u64,
    pub(crate) requests: u64,
    pub(crate) changes: u64,
    /// A second CPU's `dsb` was the first to return.
    pub(crate) joined: u64,
    /// A `TLBI` was finished with no `dsb`, as nobody had to be waited for.
    pub(crate) alone: u64,
    /// A `dsb` did not wait for a CPU that was asked and stood still.
    pub(crate) held: u64,
    /// A high half went as it had too many frames.
    pub(crate) given_up: u64,
    pub(crate) reused_tables: u64,
    /// Programs that came to a library or left it, had rights behind their link changed, got another table of level 2 or another
    /// root, and came back after they had been retired; blocks that were split, and parts of these taken away.
    pub(crate) shapes: [u64; 8],
    /// Another vCPU moved one's own page.
    pub(crate) moved: u64,
    /// Pages of tables that nobody could write unseen at the end, and how often one was written after that.
    pub(crate) kept: u64,
    pub(crate) written: u64,
    /// So often a vCPU found the word of a page that somebody had found when he last read that.
    pub(crate) by_word: u64,
}

impl Counts {
    pub(crate) fn add(&mut self, other: &Counts) {
        self.loads += other.loads;
        self.stores += other.stores;
        self.by_hand += other.by_hand;
        self.known += other.known;
        self.faults += other.faults;
        self.requests += other.requests;
        self.changes += other.changes;
        self.joined += other.joined;
        self.alone += other.alone;
        self.held += other.held;
        self.given_up += other.given_up;
        self.reused_tables += other.reused_tables;
        for (own, other) in self.shapes.iter_mut().zip(other.shapes) {
            *own += other;
        }
        self.moved += other.moved;
        self.kept += other.kept;
        self.written += other.written;
        self.by_word += other.by_word;
    }
}

/// A page that one CPU alone uses: the place of its entry, and its address.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Own {
    pub(crate) entry: u64,
    pub(crate) va: u64,
}

impl Own {
    /// What the entry holds while the page is at `pa`.
    pub(crate) fn at(self, pa: u64) -> u64 {
        let rights = Rights {
            flag: true,
            user: false,
            write: false,
        };
        entry(pa, PAGE_BITS, rights, self.va >> 63 != 0, false)
    }
}

pub(crate) struct Guest {
    pub(crate) spaces: Vec<Space>,
    /// For each CPU an address space with a page of its own, and a page of the kernel's.
    pub(crate) own: Vec<(Space, [Own; 2])>,
    pub(crate) moves: Vec<[Move; 2]>,
    regions: Vec<Region>,
    slots: Vec<Slot>,
    /// Those that most of what happens is about.
    hot: Vec<usize>,
    /// The region that all programs reach by one table, each through an entry of its own, if most is about that: then its table is seldom
    /// written, so that the vCPUs keep what it says, and it is those entries that go, while a `TLBI` names one program's number.
    libraries: Option<usize>,
    /// Two tables of pages for the same addresses, of which each program has one or none.
    shared: [usize; 2],
    programs: Vec<Program>,
    /// The CPUs' spaces, and those they are about to enter.
    at: Vec<[Option<usize>; 2]>,
    /// Whether programs change their tables above the last level one by one.
    pub(crate) turns_over: bool,
    /// Pages for tables that nothing leads to.
    spare: Vec<u64>,
    /// The addresses, and their bits, that the last changes were for. A CPU that has missed one goes wrong there and nowhere else.
    recent: VecDeque<(u64, u32)>,
    /// The words of the tables that aren't 0, as they will be when all stores that were planned are done.
    known: BTreeMap<u64, u64>,
    pages: Vec<Page>,
    changes: Vec<Change>,
    pub(crate) questions: Vec<Option<Question>>,
    pub(crate) counts: Counts,
    /// The tables' first contents.
    first: Vec<(u64, u64)>,
}

/// What a CPU stores to change the tables, and the change that then needs a `TLBI`.
pub(crate) struct Plan {
    pub(crate) stores: Vec<Pending>,
    pub(crate) change: Option<usize>,
}

fn entry(pa: u64, bits: u32, rights: Rights, global: bool, device: bool) -> u64 {
    let kind = if bits == BLOCK_BITS { 1 } else { 3 };
    pa | kind
        | u64::from(device) << 2
        | u64::from(rights.user) << 6
        | u64::from(!rights.write) << 7
        | u64::from(rights.flag) << 10
        | u64::from(!global) << 11
        | u64::from(bits == RUN_BITS) << 52
}

/// An address space of these tables.
fn space_of(asid: u16, ttbr0: u64, ttbr1: u64) -> Space {
    let registers = Registers {
        sctlr: 1,
        tcr: 17 | 17 << 16 | 2 << 14 | 1 << 30 | 5 << 32 | 1 << 36,
        ttbr0: ttbr0 | u64::from(asid) << 48,
        ttbr1,
        mair: 0x04ff,
        pa_bits: PA_BITS,
        wide: false,
    };
    Space {
        key: Key { asid, table: ttbr0 },
        regime: Regime::new(&registers).unwrap(),
    }
}

impl Guest {
    /// `spaces`: 2 to 4 address spaces. The first and the third have the same number, and the third
    /// no low half: so a kernel keeps itself off a program's memory without changing the number.
    pub(crate) fn new(random: &mut Random, spaces: usize, cpus: usize) -> Guest {
        let mut tables = (0..64).map(|n| TABLES + n * PAGE);
        let mut table = || tables.next().unwrap();
        let asids = [1u16, 2, 1, 3];
        let ttbr1: HashMap<u16, u64> = [1, 2, 3].map(|asid| (asid, table())).into();
        let ttbr0: Vec<u64> = asids.iter().map(|_| table()).collect();
        let mut g = Guest {
            spaces: Vec::new(),
            own: Vec::new(),
            moves: vec![[Move::Anybody; 2]; cpus],
            regions: Vec::new(),
            slots: Vec::new(),
            hot: Vec::new(),
            libraries: None,
            shared: [0; 2],
            programs: Vec::new(),
            at: vec![[None; 2]; cpus],
            turns_over: random.one_in(2),
            // The last page is left alone.
            spare: vec![TABLES_END - 2 * PAGE, TABLES_END - 3 * PAGE],
            recent: VecDeque::new(),
            known: BTreeMap::new(),
            pages: Vec::new(),
            changes: Vec::new(),
            questions: (0..cpus).map(|_| None).collect(),
            counts: Counts::default(),
            first: Vec::new(),
        };
        for (n, asid) in asids.iter().enumerate().take(spaces) {
            g.spaces.push(space_of(*asid, ttbr0[n], ttbr1[asid]));
        }
        let full: Vec<usize> = (0..spaces).filter(|n| *n != 2).collect();
        let (shared, kernel, kernel_pages) = (table(), table(), table());
        let small = |at: u64| (at, PAGE_BITS);
        let windows = table();
        g.first.push((kernel + 2 * 8, windows | 3));
        // All tables, for the kernel alone.
        let all_tables = table();
        g.first.push((kernel + 3 * 8, TABLES | 0x401));
        g.first.push((kernel + 4 * 8, all_tables | 3));
        for n in 0..64 {
            g.first
                .push((all_tables + n * 8, (TABLES + n * PAGE) | 0x403));
        }
        for cpu in 0..cpus as u64 {
            let (low, near, pages, high) = (table(), table(), table(), table());
            g.first.push((low, near | 3));
            g.first.push((near + 8, pages | 3));
            g.first.push((high + 10 * 8, kernel | 3));
            let own = [
                Own {
                    entry: pages + 9 * 8,
                    va: (1 << 25) + 9 * PAGE,
                },
                Own {
                    entry: windows + cpu * 8,
                    va: (!0 << 47 | 10 << 36 | 2 << 25) + cpu * PAGE,
                },
            ];
            g.own.push((space_of(4 + cpu as u16, low, high), own));
        }
        for &n in &full {
            let (near, near_pages, far, far_pages) = (table(), table(), table(), table());
            g.first.push((ttbr0[n], near | 3));
            g.programs.push(Program {
                space: n,
                near,
                own: [g.regions.len(), g.regions.len() + 1],
                library: None,
                busy: false,
                closed: false,
                retired: false,
            });
            g.region(
                1 << 25,
                &[n],
                false,
                vec![near + 8],
                near_pages,
                None,
                &[small(0), small(1), small(5), small(700), (128, RUN_BITS)],
            );
            g.first.push((near + 3 * 8, shared | 3));
            g.first.push((near + 2 * 8, TABLES | 0x401 | 1 << 11));
            g.region(
                FAR,
                &[n],
                false,
                vec![ttbr0[n] + FAR_INDEX * 8],
                far_pages,
                Some(far + 4 * 8),
                &[small(0), small(700), small(2047)],
            );
            // The high half's own pages of an address space, as where a kernel hides itself from
            // programs.
            let (own, own_pages) = (table(), table());
            let same: Vec<usize> = (0..spaces).filter(|m| asids[*m] == asids[n]).collect();
            g.first.push((ttbr1[&asids[n]] + 1500 * 8, own | 3));
            g.first.push((ttbr1[&asids[n]] + 10 * 8, kernel | 3));
            g.region(
                !0 << 47 | 1500 << 36 | 2 << 25,
                &same,
                false,
                vec![own + 2 * 8],
                own_pages,
                None,
                &[small(3), small(4)],
            );
        }
        // A page of programs that is the same in all of them, though each has its own entry above it.
        let links = g.first.iter().filter(|(_, to)| *to == shared | 3);
        let links = links.map(|(at, _)| *at).collect();
        let pages = [small(0), small(9), (128, RUN_BITS)];
        g.shared = [g.regions.len(), g.regions.len() + 1];
        g.region(LIBRARY, &full, true, links, shared, None, &pages);
        for program in &mut g.programs {
            program.library = Some(g.shared[0]);
        }
        // And another one at the same addresses, which no program has at first.
        let other = TABLES_END - 4 * PAGE;
        g.region(LIBRARY, &[], true, Vec::new(), other, None, &pages);
        let all: Vec<usize> = (0..spaces).collect();
        g.region(
            !0 << 47 | 10 << 36 | 1 << 25,
            &all,
            true,
            vec![kernel + 8],
            kernel_pages,
            None,
            &[small(0), small(1), (128, RUN_BITS)],
        );
        // Fewer pages than places, so that a page that is given up is soon another's.
        for (from, bits, count) in [
            (0x1_0000_0000, PAGE_BITS, 8),
            (0x2_0000_0000, RUN_BITS, 2),
            (0x3_0000_0000, BLOCK_BITS, 2),
        ] {
            g.pages.extend((0..count).map(|n| Page {
                pa: from + (n << bits),
                bits,
                holder: None,
                rights: Rights {
                    flag: false,
                    user: false,
                    write: false,
                },
                device: false,
                gone: Vec::new(),
            }));
        }
        let hot = 1 + random.below(3);
        g.hot = (0..hot).map(|_| random.below(g.slots.len())).collect();
        if random.one_in(3) {
            g.hot = g.shared.iter().flat_map(|r| g.slots_of(*r)).collect();
            if !g.turns_over {
                g.hot = g.slots_of(g.shared[0]);
            }
            g.libraries = Some(g.shared[0]);
        } else if random.one_in(6) {
            // Each ASID's own pages of the high half, at the same addresses. All spaces of a vCPU share its tables there.
            let is_own = |r: &Region| r.va >> 63 != 0 && !r.global;
            let own = |slot: &usize| is_own(&g.regions[g.slots[*slot].region]);
            g.hot = (0..g.slots.len()).filter(own).collect();
        }
        g.known = g.first.iter().copied().collect();
        g
    }

    #[expect(clippy::too_many_arguments, reason = "called in one place, by name")]
    fn region(
        &mut self,
        va: u64,
        spaces: &[usize],
        global: bool,
        links: Vec<u64>,
        pages: u64,
        middle: Option<u64>,
        slots: &[(u64, u32)],
    ) {
        let link = middle.map_or(pages, |m| m & !(PAGE - 1)) | 3;
        self.first.extend(links.iter().map(|at| (*at, link)));
        self.first.extend(middle.map(|m| (m, pages | 3)));
        let mut asids: Vec<u16> = spaces.iter().map(|n| self.spaces[*n].key.asid).collect();
        asids.dedup();
        self.slots.extend(slots.iter().map(|&(n, bits)| Slot {
            region: self.regions.len(),
            va: va + n * PAGE,
            bits,
            entry: pages + n * 8,
            page: None,
            busy: false,
        }));
        self.regions.push(Region {
            va,
            spaces: spaces.to_vec(),
            asids,
            global,
            limits: vec![0; spaces.len()],
            links,
            link,
            middle: middle.map(|m| (m, pages | 3)),
            blocks: middle.is_none(),
            state: State::Pages,
            busy: false,
        });
    }

    pub(crate) fn first_tables(&self) -> HashMap<u64, u64> {
        self.first.iter().copied().collect()
    }

    pub(crate) fn release(&mut self, what: Release) {
        match what {
            Release::Slot(slot) => self.slots[slot].busy = false,
            Release::Region(region) => self.regions[region].busy = false,
            Release::Change(change) => self.changes[change].seen = true,
            Release::Program(space) => self.program_of(space).busy = false,
            Release::Table(table) => self.spare.push(table),
            Release::Own(cpu, which, to) => {
                self.moves[cpu][which] = to.map_or(Move::Anybody, Move::Told);
            }
        }
    }

    fn a_slot(&self, random: &mut Random) -> usize {
        if random.one_in(4) {
            random.below(self.slots.len())
        } else {
            random.pick(&self.hot)
        }
    }

    /// Where the entry for the page at `va` is.
    pub(crate) fn entry_of(&self, space: usize, va: u64) -> u64 {
        let slot = self
            .slots
            .iter()
            .find(|s| {
                let r = &self.regions[s.region];
                r.va == va >> BLOCK_BITS << BLOCK_BITS && r.spaces.contains(&space)
            })
            .unwrap();
        (slot.entry & !(PAGE - 1)) + (va >> PAGE_BITS & 0x7ff) * 8
    }

    /// The table whose entries lead to tables of pages, or to blocks, around `va`.
    pub(crate) fn table_above(&self, space: usize, va: u64) -> u64 {
        let here =
            |r: &&Region| r.va == va >> BLOCK_BITS << BLOCK_BITS && r.spaces.contains(&space);
        self.regions.iter().find(here).unwrap().links[0] & !(PAGE - 1)
    }

    /// An address that is mapped now and then.
    pub(crate) fn any_address(&self, random: &mut Random) -> u64 {
        let slot = &self.slots[self.a_slot(random)];
        let from = if random.one_in(5) {
            (self.regions[slot.region].va, BLOCK_BITS)
        } else {
            (slot.va, slot.bits)
        };
        from.0 + (random.next() & ((1 << from.1) - 1))
    }

    /// The same, or one by which the tables are written.
    pub(crate) fn any_place(&self, random: &mut Random) -> u64 {
        if random.one_in(6) {
            random.pick(&WINDOWS) + (random.next() % (TABLES_END - TABLES))
        } else {
            self.any_address(random)
        }
    }

    /// An address for an access in `space`: mostly one that is mapped there, or was until a moment ago.
    pub(crate) fn address_in(&self, random: &mut Random, space: usize) -> u64 {
        if !self.recent.is_empty() && random.one_in(3) {
            let (va, bits) = self.recent[random.below(self.recent.len())];
            let near = |slot: &&Slot| {
                let bits = bits.max(slot.bits);
                slot.va >> bits == va >> bits && self.regions[slot.region].spaces.contains(&space)
            };
            let slots: Vec<_> = self.slots.iter().filter(near).collect();
            if !slots.is_empty() {
                let slot = random.pick(&slots);
                // Of what was for a block, also where no smaller page is.
                let (va, bits) = if bits == BLOCK_BITS && random.one_in(2) {
                    (va, bits)
                } else {
                    (slot.va, slot.bits)
                };
                return va + (random.next() & ((1 << bits) - 1));
            }
        }
        for _ in 0..8 {
            let n = self.a_slot(random);
            let slot = &self.slots[n];
            let region = &self.regions[slot.region];
            let block = matches!(region.state, State::Block(_) | State::Split(_));
            if region.spaces.contains(&space) && (block || slot.page.is_some()) {
                return slot.va + (random.next() & ((1 << slot.bits) - 1));
            }
        }
        self.any_address(random)
    }

    fn check(&self, u: &Use) -> Result<(), String> {
        let page = self.pages.iter().find(|p| p.pa == u.pa >> p.bits << p.bits);
        let page = page.ok_or("an access goes where no page is")?;
        let (region, va) = page.holder.ok_or("an access reaches a freed page")?;
        let here = &self.regions[region];
        let Some(member) = here.spaces.iter().position(|space| *space == u.space) else {
            return Err("an access reaches a page of another address space".into());
        };
        if u.va.wrapping_sub(va) != u.pa - page.pa {
            return Err("an access reaches the page of another address".into());
        }
        let r = page.rights;
        if !r.flag || u.write && !r.write || u.user && !r.user {
            return Err(format!("an access uses a right that is gone: {r:?}"));
        }
        // An entry for a block has none above it that takes rights away.
        let limits = here.limits[member];
        let is_limited = u.write && limits & READ_ONLY != 0 || u.user && limits & NO_USER != 0;
        if page.bits != BLOCK_BITS && is_limited {
            return Err("an access uses a right that is gone behind its link".into());
        }
        if page
            .gone
            .iter()
            .any(|(at, bits)| u.va >> bits == at >> bits)
        {
            return Err("an access reaches a part of a block that is gone".into());
        }
        if page.device && !is_plain(u.pa, 1) && !u.by_hand {
            return Err("an ordinary access reaches a device".into());
        }
        Ok(())
    }

    fn free_page(&self, random: &mut Random, bits: u32) -> Option<usize> {
        let free = |n: &usize| self.pages[*n].bits == bits && self.pages[*n].holder.is_none();
        let free: Vec<usize> = (0..self.pages.len()).filter(free).collect();
        (!free.is_empty()).then(|| random.pick(&free))
    }

    fn slots_of(&self, region: usize) -> Vec<usize> {
        let of = |n: &usize| self.slots[*n].region == region;
        (0..self.slots.len()).filter(of).collect()
    }

    fn idle(&self, region: usize) -> bool {
        !self.regions[region].busy && self.slots_of(region).iter().all(|n| !self.slots[*n].busy)
    }

    /// Gives a page to an address, and the entries that say so.
    fn give(
        &mut self,
        random: &mut Random,
        page: usize,
        region: usize,
        va: u64,
        entry_at: &[u64],
    ) -> Vec<Pending> {
        let rights = Rights {
            flag: !random.one_in(8),
            user: !random.one_in(4),
            write: !random.one_in(4),
        };
        let p = &mut self.pages[page];
        p.holder = Some((region, va));
        p.rights = rights;
        p.device = p.bits == PAGE_BITS && random.one_in(6);
        self.entries(page, entry_at)
    }

    /// The entries for a page as its rights are now.
    fn entries(&self, page: usize, entry_at: &[u64]) -> Vec<Pending> {
        let p = &self.pages[page];
        self.entries_with(page, entry_at, p.rights)
    }

    fn entries_with(&self, page: usize, entry_at: &[u64], rights: Rights) -> Vec<Pending> {
        let p = &self.pages[page];
        let global = p.holder.is_some_and(|(r, _)| self.regions[r].global);
        let value = |pa| entry(pa, p.bits, rights, global, p.device);
        let count = if p.bits == RUN_BITS { 128 } else { 1 };
        let all = entry_at
            .iter()
            .flat_map(|at| (0..count).map(move |n| (at + n * 8, n * PAGE)));
        all.map(|(at, n)| Pending::Table(at, value(p.pa + n)))
            .collect()
    }

    fn cleared(&self, slot: usize) -> Vec<Pending> {
        let s = &self.slots[slot];
        let count = if s.bits == RUN_BITS { 128 } else { 1 };
        (0..count)
            .map(|n| Pending::Table(s.entry + n * 8, 0))
            .collect()
    }

    fn change(
        &mut self,
        (target, table): (Target, bool),
        after: Vec<After>,
        mut stores: Vec<Pending>,
    ) -> Plan {
        let change = self.changes.len();
        self.changes.push(Change {
            target,
            table,
            after,
            seen: false,
            done: false,
        });
        stores.push(Pending::Release(Release::Change(change)));
        Plan {
            stores,
            change: Some(change),
        }
    }

    /// Something that the ARM system does to its tables, if what the dice say can be done now.
    pub(crate) fn plan(&mut self, random: &mut Random) -> Option<Plan> {
        let plan = self.any_plan(random)?;
        self.note(&plan.stores);
        Some(plan)
    }

    /// What the tables hold once these are done.
    fn note(&mut self, stores: &[Pending]) {
        for store in stores {
            match *store {
                Pending::Table(at, 0) => {
                    self.known.remove(&at);
                }
                Pending::Table(at, value) => {
                    self.known.insert(at, value);
                }
                _ => {}
            }
        }
    }

    fn any_plan(&mut self, random: &mut Random) -> Option<Plan> {
        let slot = self.a_slot(random);
        let region = self.slots[slot].region;
        if random.one_in(25) {
            return self.end_space(random);
        }
        let often = if self.libraries.is_some() { 3 } else { 8 };
        if self.turns_over
            && random.one_in(often)
            && let Some(plan) = self.plan_program(random)
        {
            return Some(plan);
        }
        if self.libraries.is_some() && self.shared.contains(&region) {
            let slots = self.slots_of(region);
            let is_empty = |n: &&usize| self.slots[**n].page.is_none();
            let mut empty = slots.iter().filter(is_empty).copied();
            return match (self.regions[region].state, empty.next()) {
                // There are few runs of pages, and nobody waits for one.
                (State::Pages, Some(n)) if self.slots[n].bits == PAGE_BITS || random.one_in(2) => {
                    self.plan_slot(random, n, false)
                }
                (State::Pages, _) if random.one_in(2) => None,
                (State::Split(_), _) if random.one_in(2) => self.plan_slot(random, slot, true),
                // What went is soon there again, before all have looked.
                _ => self.plan_region(random, region),
            };
        }
        if random.one_in(4) {
            return self.plan_region(random, region);
        }
        let less = random.one_in(2);
        self.plan_slot(random, slot, less)
    }

    /// What a kernel does about a fault: it maps the page, or gives the right that was missing.
    pub(crate) fn plan_for(&mut self, random: &mut Random, space: usize, va: u64) -> Option<Plan> {
        let plan = self.plan_there(random, space, va)?;
        self.note(&plan.stores);
        Some(plan)
    }

    fn plan_there(&mut self, random: &mut Random, space: usize, va: u64) -> Option<Plan> {
        let here = |s: &Slot| {
            self.regions[s.region].spaces.contains(&space) && s.va == va >> s.bits << s.bits
        };
        let slot = self.slots.iter().position(here)?;
        let region = self.slots[slot].region;
        if self.regions[region].state == State::Nothing {
            return self.plan_region(random, region);
        }
        let r = &self.regions[region];
        let member = r.spaces.iter().position(|of| *of == space)?;
        if r.limits[member] != 0
            && random.one_in(2)
            && let Some(program) = self.programs.iter().position(|p| p.space == space)
        {
            return self.plan_limits(random, program, r.limits[member]);
        }
        self.plan_slot(random, slot, false)
    }

    /// Changes one page: takes it or a right of it away, with `less`, or else gives one.
    fn plan_slot(&mut self, random: &mut Random, slot: usize, less: bool) -> Option<Plan> {
        let region = self.slots[slot].region;
        let r = &self.regions[region];
        if r.busy || self.slots[slot].busy {
            return None;
        }
        if let State::Split(page) = r.state {
            return Some(self.plan_part(page, slot));
        }
        if r.state != State::Pages {
            return None;
        }
        self.slots[slot].busy = true;
        let (va, bits, at) = {
            let s = &self.slots[slot];
            (s.va, s.bits, [s.entry])
        };
        let target = Target::Mapping { region, va, bits };
        let Some(page) = self.slots[slot].page else {
            let Some(page) = self.free_page(random, bits) else {
                self.slots[slot].busy = false;
                return None;
            };
            let mut stores = self.give(random, page, region, va, &at);
            self.slots[slot].page = Some(page);
            stores.push(Pending::Release(Release::Slot(slot)));
            return Some(Plan {
                stores,
                change: None,
            });
        };
        if less && random.one_in(2) {
            let after = vec![After::Free(page), After::SlotEmpty(slot)];
            let stores = self.cleared(slot);
            return Some(self.change((target, false), after, stores));
        }
        let old = self.pages[page].rights;
        if less || old.flag && old.user && old.write && random.one_in(4) {
            let mut new = old;
            match random.below(3) {
                0 => new.flag = false,
                1 => new.user = false,
                _ => new.write = false,
            }
            if random.one_in(3) {
                // Break before make, as for all 128 entries of a run, or where the memory's type changes too.
                let device = bits == PAGE_BITS && random.one_in(2);
                let after = vec![After::Make(slot, page, new, device)];
                let stores = self.cleared(slot);
                return Some(self.change((target, false), after, stores));
            }
            let stores = self.entries_with(page, &at, new);
            let after = vec![After::Rights(page, new), After::SlotReady(slot)];
            return Some(self.change((target, false), after, stores));
        }
        // More rights need no `TLBI`: whoever still has the old entry faults and looks again.
        self.pages[page].rights = Rights {
            flag: true,
            user: old.user || random.one_in(2),
            write: old.write || random.one_in(2),
        };
        let mut stores = self.entries(page, &at);
        stores.push(Pending::Release(Release::Slot(slot)));
        Some(Plan {
            stores,
            change: None,
        })
    }

    /// What a table has in place of a block for one of its parts.
    fn part_entries(&self, page: usize, slot: usize) -> Vec<Pending> {
        let (p, s) = (&self.pages[page], &self.slots[slot]);
        let r = &self.regions[s.region];
        let count = if s.bits == RUN_BITS { 128 } else { 1 };
        let one = |n: u64| {
            let pa = p.pa + (s.va - r.va) + n * PAGE;
            let value = entry(pa, s.bits, p.rights, r.global, p.device);
            Pending::Table(s.entry + n * 8, value)
        };
        (0..count).map(one).collect()
    }

    /// Takes a part of a block away that a table stands for, or gives it back.
    fn plan_part(&mut self, page: usize, slot: usize) -> Plan {
        self.slots[slot].busy = true;
        let s = &self.slots[slot];
        let (region, part) = (s.region, (s.va, s.bits));
        if self.pages[page].gone.contains(&part) {
            self.pages[page].gone.retain(|gone| *gone != part);
            let mut stores = self.part_entries(page, slot);
            stores.push(Pending::Release(Release::Slot(slot)));
            return Plan {
                stores,
                change: None,
            };
        }
        self.counts.shapes[7] += 1;
        let target = Target::Mapping {
            region,
            va: part.0,
            bits: part.1,
        };
        let after = vec![After::Part(page, part), After::SlotReady(slot)];
        let stores = self.cleared(slot);
        self.change((target, false), after, stores)
    }

    fn program_of(&mut self, space: usize) -> &mut Program {
        let of = |p: &&mut Program| p.space == space;
        self.programs.iter_mut().find(of).unwrap()
    }

    /// A CPU is about to use a space: where it is, if it is open now.
    pub(crate) fn go_to(&mut self, cpu: usize, space: usize) -> Option<Space> {
        let is_closed = |p: &Program| p.space == space && p.closed;
        if self.programs.iter().any(is_closed) {
            return None;
        }
        self.at[cpu][1] = Some(space);
        Some(self.spaces[space])
    }

    /// It uses that one, and no other any more.
    pub(crate) fn arrived(&mut self, cpu: usize) {
        self.at[cpu] = [self.at[cpu][1], None];
    }

    /// Whether a CPU that goes from one program to another has to forget the libraries' pages, by ARM's rules: they are global.
    pub(crate) fn have_other_libraries(&self, spaces: [usize; 2]) -> bool {
        let [one, other] = spaces.map(|space| {
            let has = |r: &&usize| self.regions[**r].spaces.contains(&space);
            self.shared.iter().find(has).map(|&region| {
                let r = &self.regions[region];
                let member = r.spaces.iter().position(|of| *of == space).unwrap();
                (region, r.limits[member])
            })
        });
        one != other
    }

    fn library_link(program: &Program) -> u64 {
        program.near + (LIBRARY >> BLOCK_BITS) * 8
    }

    /// What leads to a region now, for a space with these limits.
    fn link_value(&self, region: usize, limits: u64) -> u64 {
        let r = &self.regions[region];
        match r.state {
            State::Nothing => 0,
            State::Pages | State::Split(_) => r.link | limits,
            State::Block(page) => {
                let p = &self.pages[page];
                entry(p.pa, p.bits, p.rights, r.global, p.device)
            }
        }
    }

    fn join(&mut self, region: usize, program: usize, limits: u64) {
        let (space, at) = {
            let p = &mut self.programs[program];
            p.library = Some(region);
            (p.space, Self::library_link(p))
        };
        let r = &mut self.regions[region];
        r.spaces.push(space);
        r.links.push(at);
        r.limits.push(limits);
        r.asids.push(self.spaces[space].key.asid);
    }

    fn leave(&mut self, region: usize, space: usize) {
        self.program_of(space).library = None;
        let r = &mut self.regions[region];
        let member = r.spaces.iter().position(|of| *of == space).unwrap();
        r.spaces.remove(member);
        r.links.remove(member);
        r.limits.remove(member);
        r.asids.remove(member);
    }

    /// Something about one program's tables above the last level.
    fn plan_program(&mut self, random: &mut Random) -> Option<Plan> {
        let program = random.below(self.programs.len());
        let Program {
            space,
            busy,
            retired,
            ..
        } = self.programs[program];
        if retired {
            return random.one_in(3).then(|| self.plan_return(random, program));
        }
        if busy {
            return None;
        }
        let is_there = self.at.iter().flatten().any(|at| *at == Some(space));
        let may_close = !is_there && self.programs.iter().all(|p| !p.closed);
        match random.below(10) {
            0..=2 if may_close => self.plan_root(random, program),
            3 | 4 if may_close => self.retire(program),
            5 | 6 => self.plan_near(random, program),
            _ => self.plan_library(random, program),
        }
    }

    /// The program comes to a library, or leaves the one it has, or its link takes other rights away.
    fn plan_library(&mut self, random: &mut Random, program: usize) -> Option<Plan> {
        let (space, library) = (self.programs[program].space, self.programs[program].library);
        let region = library.unwrap_or_else(|| random.pick(&self.shared));
        if !self.idle(region) {
            return None;
        }
        let state = self.regions[region].state;
        if library.is_some() && state == State::Pages && random.one_in(2) {
            let which = random.pick(&[NO_USER, READ_ONLY]);
            return self.plan_limits(random, program, which);
        }
        self.counts.shapes[usize::from(library.is_some())] += 1;
        let at = Self::library_link(&self.programs[program]);
        self.programs[program].busy = true;
        self.regions[region].busy = true;
        if library.is_none() {
            let limits = self.any_limits(random, state);
            self.join(region, program, limits);
            let stores = vec![
                Pending::Table(at, self.link_value(region, limits)),
                Pending::Release(Release::Region(region)),
                Pending::Release(Release::Program(space)),
            ];
            return Some(Plan {
                stores,
                change: None,
            });
        }
        let after = vec![
            After::Left(region, space),
            After::RegionReady(region),
            After::ProgramReady(space),
        ];
        let target = Target::Upper {
            space,
            va: LIBRARY,
            bits: BLOCK_BITS,
            global: true,
        };
        let table = !matches!(state, State::Block(_));
        Some(self.change((target, table), after, vec![Pending::Table(at, 0)]))
    }

    /// Rights that a new link takes away.
    fn any_limits(&self, random: &mut Random, state: State) -> u64 {
        if !self.turns_over || state != State::Pages {
            return 0;
        }
        random.pick(&[0, 0, 0, NO_USER, READ_ONLY, NO_USER | READ_ONLY])
    }

    /// The program's link to its library takes one of these rights away, or no longer.
    fn plan_limits(&mut self, random: &mut Random, program: usize, which: u64) -> Option<Plan> {
        let (space, region) = {
            let p = &self.programs[program];
            (p.space, p.library?)
        };
        let is_idle = self.idle(region) && !self.programs[program].busy;
        if !is_idle || self.regions[region].state != State::Pages {
            return None;
        }
        self.counts.shapes[2] += 1;
        let at = Self::library_link(&self.programs[program]);
        self.programs[program].busy = true;
        let r = &mut self.regions[region];
        r.busy = true;
        let member = r.spaces.iter().position(|of| *of == space).unwrap();
        let old = r.limits[member];
        let new = if which == NO_USER | READ_ONLY {
            0
        } else {
            old ^ which
        };
        let target = Target::Upper {
            space,
            va: LIBRARY,
            bits: BLOCK_BITS,
            global: true,
        };
        if random.one_in(2) {
            // As the manual has it: nothing first.
            let after = vec![After::Limits(region, space, new, true)];
            return Some(self.change((target, true), after, vec![Pending::Table(at, 0)]));
        }
        // At once, which is more than an ARM CPU promises to follow.
        r.limits[member] = old & new;
        let after = vec![
            After::Limits(region, space, new, false),
            After::RegionReady(region),
            After::ProgramReady(space),
        ];
        let stores = vec![Pending::Table(at, r.link | new)];
        Some(self.change((target, true), after, stores))
    }

    /// The words of a table that aren't 0.
    fn words_of(&self, table: u64) -> Vec<(u64, u64)> {
        let words = self.known.range(table..table + PAGE);
        words.map(|(at, value)| (at - table, *value)).collect()
    }

    /// A page of tables holds these words, and nothing else.
    fn make_table(&self, table: u64, words: &[(u64, u64)]) -> Vec<Pending> {
        let had = self.words_of(table).into_iter().map(|(at, _)| at);
        let stays = |at: &u64| words.iter().any(|(new, _)| new == at);
        let mut stores: Vec<Pending> = had
            .filter(|at| !stays(at))
            .map(|at| Pending::Table(table + at, 0))
            .collect();
        let new = words.iter().map(|(at, value)| (table + at, *value));
        stores.extend(new.map(|(at, value)| Pending::Table(at, value)));
        stores
    }

    fn a_spare_table(&mut self, random: &mut Random) -> Option<u64> {
        (!self.spare.is_empty()).then(|| {
            let n = random.below(self.spare.len());
            self.spare.swap_remove(n)
        })
    }

    /// The program gets another table of level 2 at once, which may lack what led to its own pages or to its library.
    fn plan_near(&mut self, random: &mut Random, program: usize) -> Option<Plan> {
        let Program {
            space,
            near: old,
            own: [region, _],
            library,
            ..
        } = self.programs[program];
        if !self.idle(region) || library.is_some_and(|r| !self.idle(r)) {
            return None;
        }
        let new = self.a_spare_table(random)?;
        self.counts.shapes[3] += 1;
        self.programs[program].busy = true;
        self.programs[program].near = new;
        let mut words = self.words_of(old);
        let mut after = Vec::new();
        self.regions[region].busy = true;
        self.regions[region].links = vec![new + 8];
        if random.one_in(2) {
            words.retain(|(at, _)| *at != 8);
            after.extend(self.all_of(region));
            after.push(After::Reuse(region));
            self.regions[region].state = State::Nothing;
        } else {
            after.push(After::RegionReady(region));
        }
        let leaves = library.is_some() && random.one_in(2);
        if let Some(library) = library {
            let at = (LIBRARY >> BLOCK_BITS) * 8;
            let r = &mut self.regions[library];
            r.busy = true;
            let member = r.spaces.iter().position(|of| *of == space).unwrap();
            r.links[member] = new + at;
            if leaves {
                words.retain(|(word, _)| *word != at);
                after.push(After::Left(library, space));
            }
            after.push(After::RegionReady(library));
        }
        after.extend([After::Table(old), After::ProgramReady(space)]);
        let mut stores = self.make_table(new, &words);
        let root = self.spaces[space].key.table;
        stores.push(Pending::Table(root, new | 3));
        let target = Target::Upper {
            space,
            va: 0,
            bits: NEAR_BITS,
            global: leaves,
        };
        Some(self.change((target, true), after, stores))
    }

    /// While no CPU is there the program gets another root, with the same ASID, and may lose what it has far away.
    fn plan_root(&mut self, random: &mut Random, program: usize) -> Option<Plan> {
        let (space, [_, far]) = (self.programs[program].space, self.programs[program].own);
        if !self.idle(far) {
            return None;
        }
        let new = self.a_spare_table(random)?;
        self.counts.shapes[4] += 1;
        self.programs[program].busy = true;
        self.programs[program].closed = true;
        let Key { asid, table: old } = self.spaces[space].key;
        let high = self.spaces[space].regime.high.unwrap().table;
        self.spaces[space] = space_of(asid, new, high);
        let (mut words, mut after) = (self.words_of(old), Vec::new());
        self.regions[far].busy = true;
        let at = self.regions[far].links[0] - old;
        self.regions[far].links = vec![new + at];
        if random.one_in(2) {
            words.retain(|(word, _)| *word != at);
            after.extend(self.all_of(far));
            after.push(After::Reuse(far));
            self.regions[far].state = State::Nothing;
        } else {
            after.push(After::RegionReady(far));
        }
        after.extend([After::Table(old), After::ProgramReady(space)]);
        let stores = self.make_table(new, &words);
        Some(self.change((Target::Space(asid), false), after, stores))
    }

    /// The program has ended, and no CPU is there. The `TLBI` for its ASID can wait until that is used again, and what the
    /// others have goes on without it.
    fn retire(&mut self, program: usize) -> Option<Plan> {
        let Program {
            space,
            own,
            library,
            ..
        } = self.programs[program];
        let is_idle = |region: usize| self.idle(region);
        if !own.into_iter().chain(library).all(is_idle) {
            return None;
        }
        own.iter().for_each(|&r| self.regions[r].busy = true);
        if let Some(library) = library {
            self.leave(library, space);
        }
        let p = &mut self.programs[program];
        (p.busy, p.closed, p.retired) = (true, true, true);
        Some(Plan {
            stores: Vec::new(),
            change: None,
        })
    }

    /// Another program has the ASID and the root of one that ended.
    fn plan_return(&mut self, random: &mut Random, program: usize) -> Plan {
        self.counts.shapes[5] += 1;
        let (space, own) = (self.programs[program].space, self.programs[program].own);
        self.programs[program].retired = false;
        let at = Self::library_link(&self.programs[program]);
        let (mut stores, mut after) = (vec![Pending::Table(at, 0)], Vec::new());
        for region in own {
            if random.one_in(2) {
                after.push(After::RegionReady(region));
                continue;
            }
            stores.extend(self.all_links(region, 0));
            after.extend(self.all_of(region));
            after.push(After::Reuse(region));
            self.regions[region].state = State::Nothing;
        }
        after.push(After::ProgramReady(space));
        let asid = self.spaces[space].key.asid;
        self.change((Target::Space(asid), false), after, stores)
    }

    /// All that a region has now is gone.
    fn all_of(&self, region: usize) -> Vec<After> {
        match self.regions[region].state {
            State::Nothing => Vec::new(),
            State::Block(page) | State::Split(page) => vec![After::Free(page)],
            State::Pages => {
                let of = |n: &usize| {
                    let page = self.slots[*n].page.map(After::Free);
                    page.into_iter().chain([After::SlotEmpty(*n)])
                };
                self.slots_of(region).iter().flat_map(of).collect()
            }
        }
    }

    fn all_links(&self, region: usize, value: u64) -> Vec<Pending> {
        let r = &self.regions[region];
        let one = |(at, limits): (&u64, &u64)| {
            let limits = if value == r.link { *limits } else { 0 };
            Pending::Table(*at, value | limits)
        };
        r.links.iter().zip(&r.limits).map(one).collect()
    }

    /// The region's own tables, empty.
    fn clean_tables(&self, region: usize) -> Vec<Pending> {
        let mut stores = self.make_table(self.table_of(region), &[]);
        let middle = self.regions[region].middle;
        stores.extend(middle.map(|(at, value)| Pending::Table(at, value)));
        stores
    }

    /// Its table of pages.
    fn table_of(&self, region: usize) -> u64 {
        self.slots[self.slots_of(region)[0]].entry & !(PAGE - 1)
    }

    /// Before it is used again, a region that nothing leads to may get another page for its table, one that was of any level.
    fn take_other_table(&mut self, random: &mut Random, region: usize) {
        if !self.turns_over || self.regions[region].middle.is_some() || !random.one_in(3) {
            return;
        }
        let Some(new) = self.a_spare_table(random) else {
            return;
        };
        self.counts.shapes[6] += 1;
        let old = self.table_of(region);
        self.spare.push(old);
        self.regions[region].link = new | 3;
        for slot in self.slots_of(region) {
            let entry = &mut self.slots[slot].entry;
            *entry = *entry - old + new;
        }
    }

    fn plan_region(&mut self, random: &mut Random, region: usize) -> Option<Plan> {
        if !self.idle(region) {
            return None;
        }
        let (va, blocks) = (self.regions[region].va, self.regions[region].blocks);
        let target = Target::Mapping {
            region,
            va,
            bits: BLOCK_BITS,
        };
        let links = self.regions[region].links.clone();
        let ready = Pending::Release(Release::Region(region));
        let plan = match self.regions[region].state {
            State::Nothing => {
                let block = if blocks && random.one_in(2) {
                    self.free_page(random, BLOCK_BITS)
                } else {
                    None
                };
                let mut stores;
                if let Some(page) = block {
                    stores = self.give(random, page, region, va, &links);
                    self.regions[region].limits.fill(0);
                    self.regions[region].state = State::Block(page);
                } else {
                    self.take_other_table(random, region);
                    if self.shared.contains(&region) {
                        let any = |_| self.any_limits(random, State::Pages);
                        let limits = (0..links.len()).map(any).collect();
                        self.regions[region].limits = limits;
                    }
                    stores = self.clean_tables(region);
                    stores.extend(self.all_links(region, self.regions[region].link));
                    self.regions[region].state = State::Pages;
                }
                stores.push(ready);
                Plan {
                    stores,
                    change: None,
                }
            }
            State::Pages => {
                let mut after = self.all_of(region);
                let block = if blocks && random.one_in(3) {
                    self.free_page(random, BLOCK_BITS)
                } else {
                    None
                };
                let stores = if let Some(page) = block {
                    // A block in place of the table at once, which some CPUs allow.
                    let stores = self.give(random, page, region, va, &links);
                    self.regions[region].limits.fill(0);
                    self.regions[region].state = State::Block(page);
                    after.push(After::RegionReady(region));
                    stores
                } else {
                    self.regions[region].state = State::Nothing;
                    after.push(After::Reuse(region));
                    self.all_links(region, 0)
                };
                self.change((target, true), after, stores)
            }
            State::Split(page) if random.one_in(2) => {
                // The block again, at once and at the same addresses. What was missing is there again.
                self.pages[page].gone.clear();
                self.regions[region].state = State::Block(page);
                let stores = self.entries(page, &links);
                self.change((target, true), vec![After::RegionReady(region)], stores)
            }
            State::Split(page) => {
                self.regions[region].state = State::Nothing;
                let after = vec![After::Free(page), After::Reuse(region)];
                let stores = self.all_links(region, 0);
                self.change((target, true), after, stores)
            }
            State::Block(page) if self.turns_over && random.one_in(2) => {
                self.counts.shapes[6] += 1;
                // A table at once that says the same for some parts, and nothing for the others.
                self.regions[region].state = State::Split(page);
                let mut stores = self.clean_tables(region);
                for slot in self.slots_of(region) {
                    stores.extend(self.part_entries(page, slot));
                }
                stores.extend(self.all_links(region, self.regions[region].link));
                if random.one_in(2) {
                    self.change((target, false), vec![After::RegionReady(region)], stores)
                } else {
                    // A CPU that goes on by the block goes to the same memory.
                    stores.push(ready);
                    Plan {
                        stores,
                        change: None,
                    }
                }
            }
            State::Block(page) => {
                let mut stores = Vec::new();
                let mut after = vec![After::Free(page)];
                if random.one_in(2) {
                    self.regions[region].state = State::Nothing;
                    after.push(After::Reuse(region));
                    stores.extend(self.all_links(region, 0));
                } else {
                    // Pages in place of the block at once.
                    stores.extend(self.clean_tables(region));
                    for slot in self.slots_of(region) {
                        let (at, bits, entry) = {
                            let s = &self.slots[slot];
                            (s.va, s.bits, s.entry)
                        };
                        if let Some(page) = self.free_page(random, bits)
                            && !random.one_in(3)
                        {
                            stores.extend(self.give(random, page, region, at, &[entry]));
                            self.slots[slot].page = Some(page);
                        }
                    }
                    stores.extend(self.all_links(region, self.regions[region].link));
                    self.regions[region].state = State::Pages;
                    after.push(After::RegionReady(region));
                }
                self.change((target, false), after, stores)
            }
        };
        self.regions[region].busy = true;
        Some(plan)
    }

    /// Everything that is one address space's alone goes, by its number.
    fn end_space(&mut self, random: &mut Random) -> Option<Plan> {
        let asid = random.pick(&self.spaces).key.asid;
        let own = |r: &Region| !r.global && r.asids == [asid];
        let regions: Vec<usize> = (0..self.regions.len())
            .filter(|n| own(&self.regions[*n]))
            .collect();
        if !regions.iter().all(|n| self.idle(*n)) {
            return None;
        }
        let (mut stores, mut after) = (Vec::new(), Vec::new());
        for region in regions {
            self.regions[region].busy = true;
            if let State::Block(page) | State::Split(page) = self.regions[region].state {
                stores.extend(self.all_links(region, 0));
                after.push(After::Free(page));
                after.push(After::Reuse(region));
                self.regions[region].state = State::Nothing;
                continue;
            }
            for slot in self.slots_of(region) {
                if let Some(page) = self.slots[slot].page {
                    stores.extend(self.cleared(slot));
                    after.push(After::Free(page));
                    after.push(After::SlotEmpty(slot));
                }
            }
            after.push(After::RegionReady(region));
        }
        Some(self.change((Target::Space(asid), false), after, stores))
    }

    /// A change that others can see and nobody has finished.
    pub(crate) fn unfinished_change(&self, random: &mut Random) -> Option<usize> {
        let open = |n: &usize| self.changes[*n].seen && !self.changes[*n].done;
        let all: Vec<usize> = (0..self.changes.len()).filter(open).collect();
        (!all.is_empty()).then(|| random.pick(&all))
    }

    /// The instructions that drop what a change took away: any that the manual lets one use.
    pub(crate) fn invalidations(&self, random: &mut Random, change: usize) -> Vec<Op> {
        let mut ops = self.some_invalidations(random, change);
        if self.changes[change].table {
            ops = ops
                .iter()
                .flat_map(|op| self.for_each_asid(change, *op))
                .collect();
        }
        assert!(self.suffice(change, &ops), "a kernel's fault: {ops:x?}");
        ops
    }

    /// The ASIDs of all programs that go by the links that a change is about.
    fn asids_of(&self, change: usize) -> Vec<u16> {
        let r = match self.changes[change].target {
            Target::Mapping { region, .. } => &self.regions[region],
            Target::Upper { space, .. } => return vec![self.spaces[space].key.asid],
            Target::Space(asid) => return vec![asid],
        };
        let mut asids = r.asids.clone();
        if r.va >> 63 != 0 && r.global {
            asids.extend(self.own.iter().map(|(space, _)| space.key.asid));
        }
        asids.sort_unstable();
        asids.dedup();
        asids
    }

    /// The same `TLBI` for each program that has a way there. If there is none by now, what they left behind has to go nevertheless.
    fn for_each_asid(&self, change: usize, op: Op) -> Vec<Op> {
        let asids = self.asids_of(change);
        match op {
            Op::Range {
                asid: Some(_),
                va,
                len,
            } if !asids.is_empty() => {
                let one = |asid| Op::Range {
                    asid: Some(asid),
                    va,
                    len,
                };
                asids.into_iter().map(one).collect()
            }
            _ => vec![op],
        }
    }

    /// Whether these drop all that a CPU may have of what a change took away, by the manual's rules for a `TLBI` by address and
    /// ASID: an entry of the final level goes if it is global or the ASID's, **one from a level above only if the ASID is the one that
    /// walked there**. Until then a CPU may go on by a table that nothing leads to any more.
    fn suffice(&self, change: usize, ops: &[Op]) -> bool {
        let is_table = self.changes[change].table;
        let (va, bits, global) = match self.changes[change].target {
            Target::Space(of) => {
                return ops.iter().any(|op| match *op {
                    Op::All => true,
                    Op::Space(asid) => asid == of,
                    Op::Range { .. } => false,
                });
            }
            Target::Mapping { region, va, bits } => (va, bits, self.regions[region].global),
            Target::Upper {
                va, bits, global, ..
            } => (va, bits, global),
        };
        // One page of a block stands for it, but neither one for a run, each of whose entries a CPU may have for itself, nor one
        // for a table.
        let covers = |from: u64, len: u64| {
            let end = from.saturating_add(len - 1);
            if is_table || bits == RUN_BITS {
                from <= va && va + ((1 << bits) - 1) <= end
            } else {
                from < va + (1 << bits) && va <= end
            }
        };
        let drops_global = |op: &Op| match *op {
            Op::All => true,
            Op::Space(_) => false,
            Op::Range { va, len, .. } => covers(va, len),
        };
        // What is one ASID's, of the last level and of those above.
        let drops = |op: &Op, of: u16| match *op {
            Op::All => true,
            Op::Space(asid) => asid == of,
            Op::Range { asid, va, len } => covers(va, len) && asid.is_none_or(|asid| asid == of),
        };
        let has_own = is_table || !global;
        (!global || ops.iter().any(drops_global))
            && (!has_own
                || self
                    .asids_of(change)
                    .into_iter()
                    .all(|of| ops.iter().any(|op| drops(op, of))))
    }

    fn some_invalidations(&self, random: &mut Random, change: usize) -> Vec<Op> {
        let is_table = self.changes[change].table;
        let (va, bits, global) = match self.changes[change].target {
            Target::Space(_) if random.one_in(6) => return vec![Op::All],
            Target::Space(asid) => return vec![Op::Space(asid)],
            Target::Mapping { region, va, bits } => (va, bits, self.regions[region].global),
            Target::Upper {
                va, bits, global, ..
            } => (va, bits, global),
        };
        let asids = self.asids_of(change);
        let all_asids = [1, 2, 3];
        let asid = if random.one_in(3) {
            None
        } else if global {
            Some(random.pick(&all_asids))
        } else {
            Some(asids[0])
        };
        let whole = Op::Range {
            asid,
            va,
            len: 1 << bits,
        };
        match random.below(12) {
            0 => vec![Op::All],
            1 | 2 if !global => asids.iter().map(|asid| Op::Space(*asid)).collect(),
            3 => {
                // Far too much, over the ends of the half.
                let start = if va >> 63 == 0 { 0 } else { 0xff80 << 48 };
                let start = random.pick(&[start, va]);
                let len = random.pick(&[1 << 56, u64::MAX]);
                vec![Op::Range {
                    asid,
                    va: start,
                    len,
                }]
            }
            // A page of a block stands for all of it. Of a run of 128 each has to be named: a CPU may have them one by one.
            4..=8 if bits == BLOCK_BITS && !is_table => {
                // Also one where a CPU may have a page of the table in place of the block by now.
                let in_it = |slot: &&Slot| slot.va >> bits == va >> bits;
                let slots: Vec<_> = self.slots.iter().filter(in_it).collect();
                let page = if random.one_in(2) {
                    random.pick(&slots).va
                } else {
                    va + (random.next() & ((1 << bits) - 1) & !(PAGE - 1))
                };
                vec![Op::Range {
                    asid,
                    va: page,
                    len: PAGE,
                }]
            }
            _ => vec![whole],
        }
    }

    /// Any `TLBI` at all: one is always allowed.
    pub(crate) fn any_invalidation(&self, random: &mut Random) -> Op {
        let asid = random.pick(&self.spaces).key.asid;
        match random.below(8) {
            0 => Op::All,
            1 => Op::Space(asid),
            _ => Op::Range {
                asid: (!random.one_in(3)).then_some(asid),
                va: self.any_place(random) & !(PAGE - 1),
                len: PAGE << random.below(4),
            },
        }
    }

    /// The `dsb` after a change's `TLBI` has returned on some CPU. What it stores next, where it is
    /// the first.
    pub(crate) fn finished(&mut self, random: &mut Random, change: usize) -> Vec<Pending> {
        if std::mem::replace(&mut self.changes[change].done, true) {
            return Vec::new();
        }
        self.counts.changes += 1;
        /// More are too many for any of them to be met.
        const RECENT: usize = 6;
        if self.recent.len() == RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back(match self.changes[change].target {
            Target::Mapping { va, bits, .. } | Target::Upper { va, bits, .. } => (va, bits),
            Target::Space(_) => (0, NEAR_BITS),
        });
        let stores = self.after(random, change);
        self.note(&stores);
        stores
    }

    fn after(&mut self, random: &mut Random, change: usize) -> Vec<Pending> {
        let mut stores = Vec::new();
        for after in self.changes[change].after.clone() {
            match after {
                After::Free(page) => {
                    self.pages[page].holder = None;
                    self.pages[page].gone.clear();
                }
                After::Rights(page, rights) => self.pages[page].rights = rights,
                After::SlotEmpty(slot) => {
                    self.slots[slot].page = None;
                    self.slots[slot].busy = false;
                }
                After::SlotReady(slot) => self.slots[slot].busy = false,
                After::RegionReady(region) => self.regions[region].busy = false,
                After::Reuse(region) => {
                    stores.extend(self.reuse(random, region));
                    stores.push(Pending::Release(Release::Region(region)));
                }
                After::Make(slot, page, rights, device) => {
                    (self.pages[page].rights, self.pages[page].device) = (rights, device);
                    stores.extend(self.entries(page, &[self.slots[slot].entry]));
                    stores.push(Pending::Release(Release::Slot(slot)));
                }
                After::Part(page, part) => self.pages[page].gone.push(part),
                After::Left(region, space) => self.leave(region, space),
                After::Limits(region, space, limits, makes) => {
                    let r = &mut self.regions[region];
                    let member = r.spaces.iter().position(|of| *of == space).unwrap();
                    r.limits[member] = limits;
                    if makes {
                        stores.extend([
                            Pending::Table(r.links[member], r.link | limits),
                            Pending::Release(Release::Region(region)),
                            Pending::Release(Release::Program(space)),
                        ]);
                    }
                }
                After::Table(table) => {
                    let mut at: Vec<u64> = self.words_of(table).iter().map(|w| w.0).collect();
                    at.extend([0, 9 * 8, FAR_INDEX * 8]);
                    let at = at.into_iter().map(|at| table + at).collect();
                    stores.extend(Self::rubbish(random, at));
                    stores.push(Pending::Release(Release::Table(table)));
                }
                After::ProgramReady(space) => {
                    let p = self.program_of(space);
                    (p.busy, p.closed) = (false, false);
                }
            }
        }
        stores
    }

    /// The tables of a region that nothing leads to hold anything at all from now on.
    fn reuse(&mut self, random: &mut Random, region: usize) -> Vec<Pending> {
        self.counts.reused_tables += 1;
        let mut at: Vec<u64> = self
            .slots_of(region)
            .iter()
            .map(|n| self.slots[*n].entry)
            .collect();
        at.extend(self.regions[region].middle.map(|(at, _)| at));
        Self::rubbish(random, at)
    }

    /// Words of tables are anything at all.
    fn rubbish(random: &mut Random, at: Vec<u64>) -> Vec<Pending> {
        at.into_iter()
            .map(|at| {
                let page = random.pick(&[0x1_0000_0000u64, 0x1_0000_4000, 0x3_0000_0000]);
                let value = match random.below(6) {
                    0 => random.next(),
                    // A table or page beyond physical memory, and one where there is no memory.
                    1 => 1 << PA_BITS | 0x403,
                    2 => 0x5_0000_0403,
                    // A page of someone else: without the access flag, a device, or simply so.
                    3 => page | 0x043,
                    4 => page | 0x447,
                    _ => page | 0x443,
                };
                Pending::Table(at, value)
            })
            .collect()
    }
}

impl World {
    pub(crate) fn used(&mut self, cpu: usize, what: &Use) {
        self.note(|| format!("cpu {cpu}: {what:x?}"));
        let counts = &mut self.guest.counts;
        if what.by_hand {
            counts.by_hand += 1;
        }
        if what.write {
            counts.stores += 1;
        } else {
            counts.loads += 1;
        }
        if let Err(why) = self.guest.check(what) {
            self.fail(&format!("{why}: {what:x?}"));
        }
    }

    /// `cpu` asks `fill` about an access.
    pub(crate) fn ask(&mut self, cpu: usize, question: Question) {
        self.guest.questions[cpu] = Some(question);
        self.answers();
    }

    /// What an ARM CPU would say in this moment is a right answer to a question that is open.
    pub(crate) fn answers(&mut self) {
        for (question, cpu) in self.guest.questions.iter_mut().zip(&self.cpus) {
            if let Some(q) = question {
                let seen = Seen(&self.tables, &cpu.buffer);
                let now = walk(&seen, &q.regime, q.va, q.user)
                    .and_then(|leaf| leaf.check(q.access, q.user, q.pan).map(|()| leaf));
                if !q.answers.contains(&now) {
                    q.answers.push(now);
                }
            }
        }
    }

    /// `fill` has answered.
    pub(crate) fn answered(&mut self, cpu: usize, answer: Option<&Result<Leaf, Fault>>) {
        let Some(q) = self.guest.questions[cpu].take() else {
            return;
        };
        if let Some(answer) = answer
            && !q.answers.contains(answer)
        {
            self.fail(&format!(
                "at no time was {answer:x?} right for {:#x}, but {:x?}",
                q.va, q.answers
            ));
        }
    }
}
