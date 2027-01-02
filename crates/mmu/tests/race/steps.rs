//! `shadow` step by step on one CPU: what is seldom enough, or exact enough, to be spelled out.
use crate::arm::{
    FAR, Guest, LONELY_TABLE, MEMORY_ENDS, MEMORY_MOVED, PAGES_OF_TABLES, SPARE_TABLE, Space,
    TABLES_AT, WINDOWS, is_plain,
};
use crate::x86::{Broken, Machine, On, RESERVED, Random, Rates};
use el1::wide::Layout;
use mmu::{
    Access, Failed, Fault, Filled, Hardware, Key, Op, Reason, Regime, Registers, Shadow, Shape,
};
use regret::Bound;

pub(crate) const PAGE: u64 = 0x4000;
pub(crate) const NEAR: u64 = 1 << 25;
pub(crate) const KERNEL: u64 = !0 << 47 | 10 << 36 | 1 << 25;
pub(crate) const PRIVATE: u64 = !0 << 47 | 1500 << 36 | 2 << 25;
pub(crate) const MEMORY: u64 = 0x1_0000_0000;
/// A page, or with its last digit 1 a block, that everyone may read and write; in one address space.
pub(crate) const OPEN: u64 = 0x443;
pub(crate) const NOT_GLOBAL: u64 = 1 << 11;

/// Nothing happens by itself, and the TLB forgets nothing that it isn't told to.
fn machine(tags: bool, frames: usize) -> (Machine, Shape) {
    machine_of(1, tags, frames, 1)
}

pub(crate) fn machine_of(seed: u64, tags: bool, frames: usize, cpus: usize) -> (Machine, Shape) {
    let shape = Shape {
        cpus,
        frames,
        sets: 3,
        log: 8,
        pages: PAGES_OF_TABLES,
        settled: 2,
        slice: 256,
    };
    let never = usize::MAX;
    let rates = Rates {
        switch: never,
        drain: never,
        speculate: never,
        stall: never,
        hold: never,
        interrupt: 1,
        as_user: 1,
        all: 0,
    };
    let mut random = Random(seed);
    let guest = Guest::new(&mut random, 4, cpus);
    let tables = guest.first_tables();
    let machine = Machine::new(random, rates, Broken::Nothing, tags, shape, guest);
    machine.world().tables = tables;
    (machine, shape)
}

struct One<'a> {
    on: On<'a>,
    shadow: Shadow,
    space: usize,
}

impl<'a> One<'a> {
    fn new(machine: &'a Machine, shape: Shape) -> One<'a> {
        let on = On { machine, cpu: 0 };
        let shadow = Shadow::new(&on, shape, 0, Some(RESERVED));
        let mut one = One {
            on,
            shadow,
            space: 0,
        };
        one.enter(0);
        one
    }

    fn enter(&mut self, space: usize) {
        let Space { key, regime } = self.on.machine.world().guest.spaces[space];
        assert_eq!(self.shadow.enter(&self.on, &regime, key), Ok(()));
        self.space = space;
    }

    /// Writes ARM's entry for the page at `va`.
    fn set(&self, va: u64, value: u64) {
        let mut w = self.on.machine.world();
        let at = w.guest.entry_of(self.space, va);
        w.tables.insert(at, value);
    }

    fn fill(&mut self, va: u64) -> Result<Filled, Failed> {
        let regime = self.on.machine.world().guest.spaces[self.space].regime;
        self.shadow
            .fill(&self.on, &regime, va, Access::Read, false, false)
    }

    fn touch(&mut self, va: u64) {
        assert_eq!(self.fill(va), Ok(Filled::Mapped), "{va:#x}");
        assert!(self.reach(va).is_some(), "{va:#x}");
    }

    fn touch_kernel(&mut self) {
        self.set(KERNEL, (MEMORY + 40 * PAGE) | OPEN);
        self.touch(KERNEL);
    }

    /// The ARM physical address that a load by the kernel reaches, without asking the monitor.
    fn reach(&self, va: u64) -> Option<u64> {
        let pa = self.on.machine.world().translate(0, va, false, false, true);
        pa.map(|pa| pa - MEMORY_MOVED)
    }

    /// The kernel writes ARM's entry for the page at `va` through a window, or by hand. How often that faulted.
    fn write(&mut self, window: Option<u64>, va: u64, value: u64) -> usize {
        let at = self.on.machine.world().guest.entry_of(self.space, va);
        self.write_at(window, at, value)
    }

    /// The same for the entry at `at`, of any level.
    fn write_at(&mut self, window: Option<u64>, at: u64, value: u64) -> usize {
        let Some(window) = window else {
            let shadow = &mut self.shadow;
            shadow.by_hand_with(&self.on, |shadow, h| shadow.writes(h, at));
            self.on.machine.world().tables.insert(at, value);
            return 0;
        };
        let to = window + (at - TABLES_AT);
        for faults in 0..3 {
            let mut w = self.on.machine.world();
            if w.translate(0, to, true, false, true).is_some() {
                w.tables.insert(at, value);
                return faults;
            }
            drop(w);
            let regime = self.on.machine.world().guest.spaces[self.space].regime;
            let filled = self
                .shadow
                .fill(&self.on, &regime, to, Access::Write, false, false);
            assert_eq!(filled, Ok(Filled::Mapped));
        }
        panic!("the store faults again and again")
    }

    /// `TLBI`s of all until nobody can write the tables in use unseen. How many of ARM's words the last one read.
    fn settle(&mut self) -> u64 {
        (0..8).map(|_| self.look()).last().unwrap()
    }

    /// One, and how many of ARM's words it read.
    fn look(&mut self) -> u64 {
        let before = self.on.machine.world().reads;
        self.invalidate_here(Op::All);
        self.on.machine.world().reads - before
    }

    /// `TLBI` for this CPU alone.
    fn invalidate_here(&mut self, op: Op) {
        let regime = self.on.machine.world().guest.spaces[self.space].regime;
        self.shadow.invalidate_here(&self.on, &regime, op);
    }

    /// The `TLBI`s that take away what several programs had by a table, and one `dsb`.
    fn tell(&mut self, each: bool, va: u64, len: u64) {
        for op in to_all(self.on.machine, each, va, len) {
            self.shadow.invalidate(&self.on, op);
        }
        self.shadow.finish(&self.on, 0);
    }

    /// How many blocks of 2 MiB are split.
    fn split(&self) -> usize {
        let w = self.on.machine.world();
        let books = self
            .shadow
            .check_tables(w.frames_at(0), |word| w.load(0, word));
        drop(w);
        books.unwrap()
    }

    /// `TLBI` and `dsb`.
    fn invalidate(&mut self, asid: Option<u16>, va: u64, len: u64) {
        self.shadow
            .invalidate(&self.on, Op::Range { asid, va, len });
        self.shadow.finish(&self.on, 0);
    }
}

/// Whatever the test was about, no frame may be lost behind it.
impl Drop for One<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        self.split();
    }
}

#[test]
fn a_page_of_a_set_that_was_evicted_is_gone_when_the_set_is_made_again() {
    for tags in [false, true] {
        let (machine, shape) = machine(tags, 16);
        let mut one = One::new(&machine, shape);
        one.set(NEAR, MEMORY | OPEN | NOT_GLOBAL);
        one.touch(NEAR);
        // Two others fill the frames: a set needs its root and three more for each of these.
        for space in [1, 3] {
            one.enter(space);
            for va in [NEAR, FAR] {
                one.set(va, (MEMORY + PAGE) | OPEN | NOT_GLOBAL);
                one.touch(va);
            }
        }
        one.space = 0;
        one.set(NEAR, 0);
        one.invalidate(Some(1), NEAR, PAGE);
        one.enter(0);
        assert_eq!(one.reach(NEAR), None);
        one.set(NEAR, (MEMORY + 2 * PAGE) | OPEN | NOT_GLOBAL);
        one.touch(NEAR);
        assert_eq!(one.reach(NEAR + 5), Some(MEMORY + 2 * PAGE + 5));
    }
}

#[test]
fn a_page_that_is_kept_apart_is_accessed_by_hand_until_it_is_not() {
    let (machine, shape) = machine(true, 32);
    let mut one = One::new(&machine, shape);
    let there = NEAR + 2 * PAGE;
    for space in [0, 1] {
        one.enter(space);
        // As many as a fault fills at once, and more.
        for n in 0..8 {
            one.set(NEAR + n * PAGE, (MEMORY + n * PAGE) | OPEN | NOT_GLOBAL);
        }
        one.touch(there);
        assert!(one.reach(there + PAGE).is_some(), "with those beside it");
    }
    for space in [1, 0] {
        one.enter(space);
        // One of its bytes, and one that is on no page.
        let on = one.on;
        one.shadow
            .keep_apart(&on, [there + 100..=there + 100, FAR..=FAR + 7]);
        assert!(one.shadow.has_apart());
        assert_eq!(one.reach(there), None);
        for n in [3, 1, 0, 7] {
            one.touch(NEAR + n * PAGE);
            assert_eq!(one.reach(there), None, "with {n}");
        }
        let Ok(Filled::ByHand(leaf)) = one.fill(there + 5) else {
            panic!("it is mapped");
        };
        assert_eq!(leaf.at(there + 5), MEMORY + 2 * PAGE + 5);
        assert_eq!(one.reach(there), None);
    }
    let on = one.on;
    one.shadow.keep_apart(&on, []);
    one.touch(there);
}

/// What `bound` knows of the page at `va` of a space, as the tables name it. It asks for it, so it is no use asking twice.
fn went(one: &One<'_>, bound: Bound, space: usize, va: u64) -> bool {
    let key = one.on.machine.world().guest.spaces[space].key;
    let name = regret::hash(&[0, key.asid.into(), key.table, va >> 14]);
    regret::needed(bound, name).is_known()
}

/// Without the feature `counts` of `regret` nothing is known.
#[test]
fn what_goes_with_a_set_is_told_and_that_it_came_again() {
    // For want of a set, and then of frames, of which each table of the last level takes one, and those above it two.
    let of_sets = (Bound::Spaces, 40, &[1, 2, 3][..], &[NEAR][..]);
    let of_frames = (Bound::Frames, 16, &[1, 3][..], &[NEAR, FAR][..]);
    for (bound, frames, others, touched) in [of_sets, of_frames] {
        let (machine, shape) = machine(true, frames);
        let mut one = One::new(&machine, shape);
        let pages = [NEAR, NEAR + 16 * PAGE];
        for va in pages {
            one.set(va, MEMORY | OPEN | NOT_GLOBAL);
            one.touch(va);
        }
        for &space in others {
            one.enter(space);
            // The third one has none of these pages.
            for &va in touched.iter().filter(|_| space != 2) {
                one.set(va, (MEMORY + PAGE) | OPEN | NOT_GLOBAL);
                one.touch(va);
            }
        }
        one.enter(0);
        one.touch(pages[0]);
        let [first, second] = pages.map(|va| went(&one, bound, 0, va));
        assert_eq!((first, second), (false, regret::ON), "{bound:?}");
    }
}

#[test]
fn a_set_that_missed_more_than_the_log_holds_starts_empty() {
    let (machine, shape) = machine(true, 40);
    for missed in [shape.log - 1, shape.log, 5 * shape.log] {
        let mut one = One::new(&machine, shape);
        one.set(NEAR, MEMORY | OPEN | NOT_GLOBAL);
        one.touch(NEAR);
        one.enter(1);
        one.space = 0;
        one.set(NEAR, 0);
        one.invalidate(Some(1), NEAR, PAGE);
        for _ in 0..missed {
            one.invalidate(Some(3), FAR, PAGE);
        }
        one.enter(0);
        assert_eq!(one.reach(NEAR), None, "after {missed}");
        one.shadow.drop_all(&one.on);
    }
}

#[test]
fn a_private_page_of_the_high_half_is_forgotten_under_every_tag() {
    // The first and the third space have the same number, so they share it.
    let (machine, shape) = machine(true, 40);
    let mut one = One::new(&machine, shape);
    one.set(PRIVATE + 3 * PAGE, MEMORY | OPEN | NOT_GLOBAL);
    one.touch(PRIVATE + 3 * PAGE);
    one.enter(2);
    assert_eq!(one.reach(PRIVATE + 3 * PAGE), Some(MEMORY));
    one.set(PRIVATE + 3 * PAGE, 0);
    one.invalidate(Some(1), PRIVATE + 3 * PAGE, PAGE);
    assert_eq!(one.reach(PRIVATE + 3 * PAGE), None);
    one.enter(0);
    assert_eq!(one.reach(PRIVATE + 3 * PAGE), None);
}

#[test]
fn a_private_page_of_the_high_half_stays_private_when_frames_run_out() {
    for before in 0..12 {
        let (machine, shape) = machine(false, 16);
        let mut one = One::new(&machine, shape);
        // At some point none is left.
        for va in tables_of_the_kernel(&one, before) {
            one.touch(va);
        }
        one.set(PRIVATE + 3 * PAGE, (MEMORY + PAGE) | OPEN | NOT_GLOBAL);
        one.touch(PRIVATE + 3 * PAGE);
        one.enter(1);
        assert_eq!(one.reach(PRIVATE + 3 * PAGE), None, "after {before} others");
    }
}

/// The kernel's part of the frames grows for as long as nobody says a `TLBI` of all. The last one or two that it left are too few
/// for a program's page: `fill` took them, gave them back and took them again, for ever and with interrupts off.
#[test]
fn a_page_of_a_program_finds_room_whatever_the_high_half_has() {
    for frames in [16, 17, 40] {
        for before in 0..frames {
            let (machine, shape) = machine(false, frames);
            let mut one = One::new(&machine, shape);
            for va in tables_of_the_kernel(&one, before) {
                one.touch(va);
            }
            for va in [NEAR, FAR] {
                one.set(va, (MEMORY + PAGE) | OPEN | NOT_GLOBAL);
                one.touch(va);
            }
        }
    }
}

/// The kernel comes to more and more of its half, more than there are frames for, and two programs go round the same few pages. Most of
/// the time these stay: as long as the kernel's part grew at their cost, each of their faults took all that the others had brought. And
/// the kernel's goes seldom.
#[test]
fn programs_keep_their_pages_while_the_kernel_comes_to_new_ones() {
    const ROUNDS: usize = 400;
    const FRAMES: usize = 40;
    let (machine, shape) = machine(false, FRAMES);
    let mut one = One::new(&machine, shape);
    // Each has a table of the last level for itself.
    let program = [0, 1, 2].map(|n| NEAR + (n << 21));
    for space in [1, 0] {
        one.enter(space);
        for va in program {
            one.set(va, (MEMORY + PAGE) | OPEN | NOT_GLOBAL);
        }
    }
    let kernel = tables_of_the_kernel(&one, 60);
    let touch = |one: &mut One<'_>, va| {
        let faults = one.reach(va).is_none();
        if faults {
            one.touch(va);
        }
        usize::from(faults)
    };
    let [mut of_programs, mut of_kernel] = [0; 2];
    for round in 0..ROUNDS {
        machine.world().steps = 0;
        for space in [0, 1] {
            // Also if the kernel's half has gone since this one was in use.
            one.enter(space);
            of_kernel += touch(&mut one, kernel[round % kernel.len()]);
            of_programs += program.map(|va| touch(&mut one, va)).iter().sum::<usize>();
        }
    }
    let accesses = ROUNDS * 2 * program.len();
    assert!(of_programs * 4 < accesses, "{of_programs} of {accesses}");
    // Each time it had more than half of all, and a page takes a table of each level at most.
    let given_up = machine.world().given_up;
    assert!(
        given_up > 0 && given_up * FRAMES / 2 < of_kernel * 3,
        "{given_up} for {of_kernel}"
    );
}

/// The kernel has over half of all frames, and two programs that are too large for the rest take turns on it. What sleeps goes then: when
/// the kernel's half went instead, at each such need, all of it had to come back.
#[test]
fn the_kernel_keeps_its_half_while_programs_take_turns_on_the_rest() {
    const FRAMES: usize = 2600;
    const OF_KERNEL: usize = 1400;
    const OF_PROGRAM: usize = 600;
    let (machine, shape) = machine(false, FRAMES);
    let mut one = One::new(&machine, shape);
    let kernel = last_tables(&one, KERNEL, OF_KERNEL);
    let program = [0, 1].map(|space| {
        one.enter(space);
        last_tables(&one, NEAR, OF_PROGRAM)
    });
    let mut faults = 0;
    for _ in 0..3 {
        for (space, program) in program.iter().enumerate() {
            one.enter(space);
            for &va in program {
                machine.world().steps = 0;
                if one.reach(va).is_none() {
                    one.touch(va);
                }
            }
            for &va in &kernel {
                machine.world().steps = 0;
                if one.reach(va).is_none() {
                    one.touch(va);
                    faults += 1;
                }
            }
        }
    }
    assert_eq!((machine.world().given_up, faults), (0, OF_KERNEL));
}

/// Pages from `from` on in the space in use, each with an x86 table of the last level for itself.
fn last_tables(one: &One<'_>, from: u64, count: usize) -> Vec<u64> {
    let mut w = one.on.machine.world();
    let table = w.guest.entry_of(one.space, from) & !(PAGE - 1);
    let above = w.guest.table_above(one.space, from);
    let all: Vec<u64> = (0..count as u64).map(|n| from + (n << 21)).collect();
    for va in &all {
        w.tables
            .insert(table + (va >> 14 & 0x7ff) * 8, MEMORY | OPEN);
        w.tables.insert(above + (va >> 25 & 0x7ff) * 8, table | 3);
    }
    all
}

/// Each in turn comes to more and more pages, more than there are frames for, while the others go round the same few: the kernel, and two
/// programs that take turns. Whoever it is, the others mostly find their pages again.
#[test]
fn whoever_wants_all_frames_leaves_the_others_theirs() {
    const ROUNDS: usize = 400;
    const FRAMES: usize = 40;
    const FEW: usize = 3;
    const KERNEL_OF_BOTH: usize = 2;
    for greedy in [KERNEL_OF_BOTH, 0, 1] {
        let (machine, shape) = machine(false, FRAMES);
        let mut one = One::new(&machine, shape);
        let count = |user| if user == greedy { 60 } else { FEW };
        let mut pages = Vec::new();
        for space in [0, 1] {
            one.enter(space);
            pages.push(tables_of(&one, NEAR, OPEN | NOT_GLOBAL, count(space)));
        }
        pages.push(tables_of(&one, KERNEL, OPEN, count(KERNEL_OF_BOTH)));
        let mut faults = [0; 3];
        for round in 0..ROUNDS {
            machine.world().steps = 0;
            for space in [0, 1] {
                one.enter(space);
                for user in [KERNEL_OF_BOTH, space] {
                    let its = &pages[user];
                    let now = if user == greedy {
                        &its[round % its.len()..][..1]
                    } else {
                        its
                    };
                    for &va in now {
                        if one.reach(va).is_none() {
                            one.touch(va);
                            faults[user] += 1;
                        }
                    }
                }
            }
        }
        // Each new page takes a table or two, so all frames are wanted again some twenty times, and each time a few of theirs go.
        let accesses = ROUNDS * FEW;
        for (user, faults) in faults.into_iter().enumerate() {
            let few = if user == greedy { ROUNDS } else { accesses / 4 };
            assert!(
                faults <= few,
                "{user} has {faults} faults, of {accesses}, as {greedy} wants all"
            );
        }
    }
}

/// Pages of the high half, each with x86 tables of its own there but for the first level.
fn tables_of_the_kernel(one: &One<'_>, count: usize) -> Vec<u64> {
    tables_of(one, KERNEL, OPEN, count)
}

/// The same from `va` on, in the space in use. ARM's entry for each has these `rights`.
fn tables_of(one: &One<'_>, va: u64, rights: u64, count: usize) -> Vec<u64> {
    let mut w = one.on.machine.world();
    let at = w.guest.entry_of(one.space, va);
    let up = (at & !(PAGE - 1)) | 3;
    let above = w.guest.table_above(one.space, va);
    w.tables.insert(at, MEMORY | rights);
    let all: Vec<u64> = (0..count as u64).map(|n| va + (n << 30)).collect();
    for va in &all {
        w.tables.insert(above + (va >> 25 & 0x7ff) * 8, up);
    }
    all
}

#[test]
fn a_range_ends_where_its_half_does() {
    let (machine, shape) = machine(false, 40);
    let mut one = One::new(&machine, shape);
    one.set(NEAR, MEMORY | OPEN | NOT_GLOBAL);
    one.set(KERNEL, (MEMORY + PAGE) | OPEN);
    let mapped = |one: &One<'_>| [one.reach(NEAR).is_some(), one.reach(KERNEL).is_some()];
    // From, how much, and whether the low and the high page are still there.
    for (va, len, left) in [
        (0, u64::MAX, [false, true]),
        (NEAR, 1 << 60, [false, true]),
        (!0 << 47, u64::MAX, [true, false]),
        (KERNEL, 1 << 47, [true, false]),
        (0xff80 << 48, u64::MAX, [true, false]),
        // The same bits as the two pages have where the tables look at them, and yet others.
        (1 << 50 | NEAR, PAGE, [true, true]),
        (KERNEL & !(1 << 50), PAGE, [true, true]),
        (NEAR, 0, [true, true]),
    ] {
        one.touch(NEAR);
        one.touch(KERNEL);
        one.invalidate(None, va, len);
        assert_eq!(mapped(&one), left, "{len:#x} at {va:#x}");
    }
}

#[test]
fn what_is_left_of_a_block_goes_with_any_address_of_it() {
    let (machine, shape) = machine(false, 40);
    let mut one = One::new(&machine, shape);
    let block = 0x3_0000_0000;
    let (link, table) = {
        let w = machine.world();
        let link = w.guest.table_above(0, NEAR) + (NEAR >> 25) * 8;
        (link, w.tables[&link])
    };
    machine
        .world()
        .tables
        .insert(link, block | 0x441 | NOT_GLOBAL);
    one.touch(NEAR);
    assert_eq!(one.reach(NEAR + 0x123_4567), Some(block + 0x123_4567));
    // Pages in its place at once, one of 16 KiB and one of 2 MiB, and the CPU meets one of them
    // before the `TLBI`.
    machine.world().tables.insert(link, table);
    one.set(NEAR + PAGE, MEMORY | OPEN | NOT_GLOBAL);
    let run = 0x2_0000_0000;
    for n in 0..128 {
        let value = (run + n * PAGE) | OPEN | NOT_GLOBAL | 1 << 52;
        one.set(NEAR + (128 + n) * PAGE, value);
    }
    for met in [NEAR + PAGE, NEAR + 128 * PAGE] {
        one.touch(met);
        one.invalidate(Some(1), met, PAGE);
        assert_eq!(one.reach(NEAR + 0x123_4567), None);
        machine
            .world()
            .tables
            .insert(link, block | 0x441 | NOT_GLOBAL);
        one.touch(NEAR);
        machine.world().tables.insert(link, table);
    }
}

#[test]
fn the_monitors_own_place_is_not_the_arm_systems_to_map() {
    let (machine, shape) = machine(false, 16);
    let mut one = One::new(&machine, shape);
    let top = {
        let w = machine.world();
        w.guest.spaces[0].regime.high.unwrap().table
    };
    let va = 0xffff_0000_0000_0000 | (RESERVED.0 as u64) << 39;
    let block_table = machine.world().guest.table_above(0, KERNEL);
    let mut w = machine.world();
    w.tables
        .insert(top + (va >> 36 & 0x7ff) * 8, block_table | 3);
    w.tables.insert(block_table, 0x3_0000_0000 | 0x441);
    drop(w);
    assert_eq!(one.fill(va), Err(Failed::Reserved));
}

#[test]
fn what_lies_beyond_the_low_half_of_x86_is_done_by_hand() {
    let (machine, shape) = machine(false, 16);
    let mut one = One::new(&machine, shape);
    // The same address but for bit 47; and one where the high half has the monitor, which is its
    // place in no other half.
    let beyond = 1 << 47 | NEAR;
    let reserved = (RESERVED.0 as u64) << 39 | NEAR;
    one.set(NEAR, MEMORY | OPEN | NOT_GLOBAL);
    // Addresses of 48 bits: two entries of one more level, of which both lead to the same table.
    let mut regime = machine.world().guest.spaces[0].regime;
    let low = regime.low.as_mut().unwrap();
    let top = SPARE_TABLE;
    {
        let mut w = machine.world();
        let near = w.guest.table_above(0, NEAR) | 3;
        let index = reserved >> 36 & 0x7ff;
        w.tables.insert(low.table + index * 8, near);
        w.tables.insert(top, low.table | 3);
        w.tables.insert(top + 8, low.table | 3);
    }
    (low.bits, low.first, low.table) = (48, 0, top);
    let mut fill = |va| {
        one.shadow
            .fill(&one.on, &regime, va, Access::Read, false, false)
    };
    for va in [beyond, reserved] {
        let filled = fill(va);
        assert!(
            matches!(filled, Ok(Filled::ByHand(leaf)) if leaf.pa == MEMORY),
            "{va:#x}: {filled:x?}"
        );
    }
    let unmapped = Fault {
        reason: Reason::Translation,
        level: 3,
    };
    assert_eq!(fill(1 << 47 | FAR), Err(Failed::Arm(unmapped)));
    assert_eq!(one.reach(NEAR), None);
    let filled = one
        .shadow
        .fill(&one.on, &regime, NEAR, Access::Read, false, false);
    assert_eq!(filled, Ok(Filled::Mapped));
    assert_eq!(one.reach(NEAR), Some(MEMORY));
}

/// The TLB has one of the kernel's small pages, global as they all are, in the middle of a large one of the program's. No fault takes it out of
/// the TLB here: Intel's manual promises that for what has the tag in use.
#[test]
fn a_program_finds_its_page_where_the_tlb_has_one_of_the_kernels() {
    const SMALL: u64 = KERNEL + 3 * PAGE;
    const LAYOUT: Layout = Layout::CLASHING;
    // Where x86 has it too.
    let large = LAYOUT
        .to_x86(SMALL)
        .unwrap()
        .wrapping_sub(LAYOUT.added(true));
    let (machine, shape) = machine(true, 40);
    machine.world().wide = Some(LAYOUT);
    let on = On {
        machine: &machine,
        cpu: 0,
    };
    let mut shadow = Shadow::new(&on, shape, 0, Some(RESERVED));
    shadow.widen(&on, LAYOUT, 0);
    let mut one = One {
        on,
        shadow,
        space: 0,
    };
    one.enter(0);
    one.set(SMALL, MEMORY | OPEN & !0x40);
    let regime = machine.world().guest.spaces[0].regime;
    let top = regime.low.unwrap().table;
    machine.world().tables.extend([
        (top + (large >> 36 & 0x7ff) * 8, SPARE_TABLE | 3),
        (
            SPARE_TABLE + (large >> 25 & 0x7ff) * 8,
            (MEMORY + (1 << 25)) | 0x441 | NOT_GLOBAL,
        ),
    ]);
    let its = MEMORY + (1 << 25) + 3 * PAGE + MEMORY_MOVED;
    let mut refused = 0;
    for round in 0..16 {
        if round == 0 {
            one.touch(SMALL);
        }
        let kernels = machine.world().translate(0, SMALL, false, false, false);
        assert_eq!(kernels, Some(MEMORY + MEMORY_MOVED), "{round}");
        let before = machine.world().translate(0, large, false, true, false);
        // Of two entries for one address the CPU may take either. Never is it the kernel's page.
        assert!(before.is_none_or(|at| at == its), "{round}: {before:x?}");
        refused += usize::from(before.is_none());
        let filled = one
            .shadow
            .fill(&one.on, &regime, large, Access::Read, true, false);
        assert_eq!(filled, Ok(Filled::Mapped), "{round}");
        let after = machine.world().translate(0, large, false, true, false);
        assert_eq!(after, Some(its), "{round}");
    }
    assert!(refused > 1, "the kernel's entry was in nobody's way");
}

#[test]
fn a_low_page_of_the_kernels_own_is_mapped_until_units_do_ldtr() {
    /// EL0 has no access to it.
    const OWN: u64 = OPEN & !0x40;
    let (machine, shape) = machine(true, 40);
    let mut one = One::new(&machine, shape);
    let [own, open] = [NEAR, NEAR + PAGE];
    for space in [0, 1] {
        one.enter(space);
        one.set(own, MEMORY | OWN | NOT_GLOBAL);
        one.set(open, (MEMORY + PAGE) | OPEN | NOT_GLOBAL);
        assert_eq!(one.shadow.low_end(), 0);
        for va in [own, open] {
            one.touch(va);
        }
    }
    // Whether a program reaches it, and the kernel with PAN.
    let others = |va| {
        [(true, false), (false, false)].map(|(user, ac)| {
            let mut w = machine.world();
            w.translate(0, va, false, user, ac).is_some()
        })
    };
    assert_eq!((others(own), others(open)), ([false, true], [true, false]));

    one.shadow.close(&one.on);
    assert_eq!(one.shadow.low_end(), 1 << 47);
    assert_eq!(one.reach(own), None);
    one.touch(open);
    for _ in 0..2 {
        let filled = one.fill(own);
        assert!(
            matches!(filled, Ok(Filled::ByHand(leaf)) if leaf.pa == MEMORY),
            "{filled:x?}"
        );
        assert_eq!(one.reach(own), None);
        // It costs nothing the second time.
        one.shadow.close(&one.on);
        assert!(one.reach(open).is_some());
    }

    // The other address space is as it was, and this one stays closed until its tables are made anew.
    one.enter(0);
    assert_eq!(one.shadow.low_end(), 0);
    assert_eq!(one.reach(own), Some(MEMORY));
    one.enter(1);
    assert_eq!(one.shadow.low_end(), 1 << 47);
    one.enter(0);
    one.shadow.drop_all(&one.on);
    one.enter(1);
    assert_eq!(one.shadow.low_end(), 0);
    one.touch(own);
}

#[test]
fn closing_leaves_the_pages_that_programs_have() {
    let (machine, shape) = machine(false, 40);
    let mut one = One::new(&machine, shape);
    one.set(NEAR, MEMORY | OPEN | NOT_GLOBAL);
    one.touch(NEAR);
    one.shadow.close(&one.on);
    assert_eq!(one.reach(NEAR), Some(MEMORY));
}

#[test]
fn many_pages_go_at_once() {
    let (machine, shape) = machine(false, 40);
    let mut one = One::new(&machine, shape);
    // 48 entries of x86 are more than are forgotten one by one.
    for base in [NEAR, KERNEL] {
        for n in 0..12 {
            one.set(base + n * PAGE, (MEMORY + n * PAGE) | OPEN);
            one.touch(base + n * PAGE);
        }
        one.invalidate(None, base, 12 * PAGE);
        for n in 0..12 {
            assert_eq!(one.reach(base + n * PAGE), None);
        }
    }
}

#[test]
fn an_entry_with_other_rights_replaces_the_old_one_in_the_tlb_too() {
    let (machine, shape) = machine(false, 40);
    let mut one = One::new(&machine, shape);
    let above = machine.world().guest.table_above(0, NEAR);
    // One page; and a run of 32 blocks, whose 512 entries are more than are forgotten one by one.
    let page = vec![(machine.world().guest.entry_of(0, FAR), MEMORY | 3)];
    let run = 0..32u64;
    let run = run.map(|n| {
        (
            above + (32 + n) * 8,
            n << 25 | 0x40_0000_0000 >> 3 | 1 | 1 << 52,
        )
    });
    let all = [(FAR, PAGE, page), (1 << 30, 1 << 30, run.collect())];
    for (va, len, entries) in all {
        let write = |rights: u64| {
            let mut w = machine.world();
            for (at, value) in &entries {
                w.tables.insert(*at, value | 0x440 | rights);
            }
        };
        // At both ends, as the last of many entries is forgotten in another way than the first.
        let store = || {
            [va, va + len - 8].map(|va| {
                let mut w = machine.world();
                w.translate(0, va, true, true, false).is_some()
            })
        };
        write(0x80);
        one.touch(va);
        assert_eq!(store(), [false; 2]);
        write(0);
        let regime = machine.world().guest.spaces[0].regime;
        let filled = one
            .shadow
            .fill(&one.on, &regime, va, Access::Write, true, false);
        assert_eq!(filled, Ok(Filled::Mapped));
        assert_eq!(store(), [true; 2]);
    }
}

#[test]
fn dropping_all_takes_every_space_and_the_kernel() {
    let (machine, shape) = machine(true, 40);
    let mut one = One::new(&machine, shape);
    for space in [1, 0] {
        one.enter(space);
        one.set(NEAR, MEMORY | OPEN | NOT_GLOBAL);
        one.touch(NEAR);
    }
    one.set(KERNEL, (MEMORY + PAGE) | OPEN);
    one.touch(KERNEL);
    one.shadow.drop_all(&one.on);
    assert!(!one.shadow.unfinished());
    for va in [KERNEL, NEAR] {
        assert_eq!(one.reach(va), None);
    }
    one.enter(1);
    assert_eq!(one.reach(NEAR), None);
}

#[test]
fn a_tlbi_for_one_cpu_leaves_what_the_tables_still_say_and_nothing_else() {
    let everything = (0, u64::MAX);
    for tags in [false, true] {
        for (asid, (va, len)) in [
            (None, everything),
            (None, (NEAR, PAGE << 4)),
            (Some(1), everything),
        ] {
            let (machine, shape) = machine(tags, 60);
            let mut one = One::new(&machine, shape);
            // In each space: stays, goes, moves, loses a right, becomes a device's, and once more what stays.
            let pages: Vec<u64> = (0..6).map(|n| NEAR + n * PAGE).collect();
            let at = |space: u64, n: u64| MEMORY + (space * 8 + n) * PAGE;
            for space in [1, 0] {
                one.enter(space);
                for (n, &va) in (0..).zip(&pages) {
                    one.set(va, at(space as u64, n) | OPEN);
                    one.touch(va);
                }
            }
            one.touch_kernel();
            for space in [1, 0] {
                one.space = space;
                one.set(pages[1], 0);
                one.set(pages[2], at(space as u64, 7) | OPEN);
                one.set(pages[3], at(space as u64, 3) | OPEN | 0x80);
                one.set(pages[4], at(space as u64, 4) | OPEN | 0x4);
            }
            one.invalidate_here(Op::Range { asid, va, len });
            assert!(!one.shadow.unfinished());
            for space in [0, 1] {
                one.enter(space);
                let left: Vec<Option<u64>> = pages.iter().map(|&va| one.reach(va)).collect();
                let stays = |n| Some(at(space as u64, n));
                assert_eq!(left, [stays(0), None, None, None, None, stays(5)]);
            }
            assert_eq!(one.reach(KERNEL), Some(MEMORY + 40 * PAGE));
        }
    }
}

#[test]
fn a_tlbi_for_one_cpu_finds_the_only_page_that_changed() {
    let pages: Vec<u64> = (0..4).map(|n| NEAR + n * PAGE).collect();
    let at = |n: usize| MEMORY + n as u64 * PAGE;
    // Nothing, another place, and one right less.
    for value in [0, at(9) | OPEN, at(2) | OPEN | 0x80] {
        for changed in 0..pages.len() {
            // It may name an address in the middle of the page.
            for (va, len) in [(0, u64::MAX), (pages[changed] + 0x2000, 0x1000)] {
                let (machine, shape) = machine(false, 40);
                let mut one = One::new(&machine, shape);
                for (n, &va) in pages.iter().enumerate() {
                    one.set(va, at(n) | OPEN);
                    one.touch(va);
                }
                one.set(pages[changed], value);
                one.invalidate_here(Op::Range {
                    asid: None,
                    va,
                    len,
                });
                for (n, &va) in pages.iter().enumerate() {
                    let left = (n != changed).then_some(at(n));
                    assert_eq!(one.reach(va), left, "{changed} is {value:#x}, {n} is seen");
                }
            }
        }
    }
}

#[test]
fn a_tlbi_for_one_cpu_finds_that_a_table_is_gone() {
    let (machine, shape) = machine(false, 40);
    let mut one = One::new(&machine, shape);
    one.set(NEAR, MEMORY | OPEN);
    one.touch(NEAR);
    let link = machine.world().guest.table_above(0, NEAR) + (NEAR >> 25) * 8;
    machine.world().tables.insert(link, 0);
    one.invalidate_here(Op::All);
    assert_eq!(one.reach(NEAR), None);
}

#[test]
fn a_table_that_was_given_up_and_used_for_something_else_is_not_walked() {
    for told in [false, true] {
        let (machine, shape) = machine(false, 40);
        let mut one = One::new(&machine, shape);
        one.set(NEAR, MEMORY | OPEN);
        one.touch(NEAR);
        let link = machine.world().guest.table_above(0, NEAR) + (NEAR >> 25) * 8;
        let table = machine.world().tables[&link];
        // Nothing leads to the table any more, and then it holds something that looks like an entry.
        machine.world().tables.insert(link, 0);
        if told {
            one.invalidate_here(Op::All);
        }
        one.set(NEAR + PAGE, (MEMORY + PAGE) | OPEN);
        let missing = |level| {
            Err(Failed::Arm(Fault {
                reason: Reason::Translation,
                level,
            }))
        };
        assert_eq!(one.fill(NEAR + PAGE), missing(2));
        assert_eq!(one.reach(NEAR + PAGE), None);
        // Another table takes its place.
        machine.world().tables.insert(link, SPARE_TABLE | 3);
        assert_eq!(one.fill(NEAR + PAGE), missing(3));
        // And the first one again.
        machine.world().tables.insert(link, table);
        one.touch(NEAR + PAGE);
        assert_eq!(one.reach(NEAR + PAGE), Some(MEMORY + PAGE));
    }
}

#[test]
fn a_fault_brings_the_pages_of_four_that_are_alike_and_no_more() {
    for asked in 0..4 {
        let (machine, shape) = machine(true, 40);
        let mut one = One::new(&machine, shape);
        let page = |n: u64| (NEAR + (4 + n) * PAGE, MEMORY + (n * 5 + 1) * PAGE);
        for n in 0..8 {
            one.set(page(n).0, page(n).1 | OPEN);
        }
        one.touch(page(asked).0);
        for n in 0..8 {
            assert_eq!(one.reach(page(n).0), (n < 4).then_some(page(n).1), "{n}");
        }
    }
}

#[test]
fn a_page_whose_entry_says_anything_else_waits_for_a_fault_of_its_own() {
    let plain = (MEMORY + 9 * PAGE) | OPEN;
    let others = [
        ("not there", plain & !1),
        ("never accessed", plain & !(1 << 10)),
        ("read only", plain | 1 << 7),
        ("the kernel's", plain & !(1 << 6)),
        ("one space's", plain | NOT_GLOBAL),
        ("other memory", plain | 1 << 2),
        ("shared otherwise", plain | 1 << 8),
        ("one of a run", plain | 1 << 52),
        ("not to run at EL1", plain | 1 << 53),
        ("not to run at EL0", plain | 1 << 54),
        ("beyond physical addresses", plain | 1 << 46),
    ];
    for (what, other) in others {
        // The odd one is the neighbour, or it is the one that is asked for.
        let (machine, shape) = machine(true, 40);
        let mut one = One::new(&machine, shape);
        one.set(NEAR, MEMORY | OPEN);
        one.set(NEAR + PAGE, other);
        one.set(NEAR + 2 * PAGE, (MEMORY + 2 * PAGE) | OPEN);
        one.touch(NEAR);
        assert_eq!(one.reach(NEAR + PAGE), None, "{what}");
        assert_eq!(one.reach(NEAR + 2 * PAGE), Some(MEMORY + 2 * PAGE));
        one.invalidate_here(Op::All);
        one.set(NEAR + 2 * PAGE, 0);
        one.set(NEAR, 0);
        one.invalidate_here(Op::All);
        one.set(NEAR, MEMORY | OPEN);
        if one.fill(NEAR + PAGE) == Ok(Filled::Mapped) {
            assert_eq!(one.reach(NEAR), None, "{what}, asked for");
        }
    }
}

#[test]
fn what_is_larger_than_a_page_comes_alone() {
    let (machine, shape) = machine(true, 40);
    let mut one = One::new(&machine, shape);
    // Read-only, as others are never written at once.
    let bits = OPEN & !2 | 1 << 7;
    let above = machine.world().guest.table_above(0, NEAR);
    let (blocks, runs) = (1 << 30, NEAR + (8 << 20));
    for n in 0..4 {
        let block = (MEMORY >> 25 << 25) + (n << 25);
        let mut w = machine.world();
        w.tables.insert(above + (32 + n) * 8, block | bits);
    }
    let run = MEMORY >> 21 << 21;
    for n in 0..512 {
        one.set(runs + n * PAGE, (run + n * PAGE) | bits | 2 | 1 << 52);
    }
    for (from, len) in [(blocks, 1 << 25), (runs, 1 << 21)] {
        one.touch(from + len);
        let there = [0, 1, 2, 3].map(|n| one.reach(from + n * len).is_some());
        assert_eq!(there, [false, true, false, false], "{len:#x}");
    }
}

#[test]
fn a_wrong_run_reaches_nothing_outside_of_itself() {
    let (machine, shape) = machine(true, 40);
    let mut one = One::new(&machine, shape);
    let from = NEAR + (8 << 20);
    let run = MEMORY >> 21 << 21;
    // The next entries say that they are of a run too, and each has the address of another.
    for n in 0..4 {
        one.set(from + n * PAGE, (run + (n << 21)) | OPEN | 1 << 7 | 1 << 52);
    }
    one.touch(from);
    for n in 1..4 {
        assert_eq!(one.reach(from + (n << 21)), None);
    }
}

#[test]
fn a_page_beside_that_is_a_table_is_not_written_unseen() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    one.touch_kernel();
    one.settle();
    let table = machine.world().guest.entry_of(0, KERNEL) & !(PAGE - 1);
    one.set(NEAR, MEMORY | OPEN);
    one.set(NEAR + PAGE, table | OPEN);
    one.touch(NEAR);
    let mut w = machine.world();
    assert!(w.translate(0, NEAR, true, false, true).is_some());
    assert_eq!(w.translate(0, NEAR + PAGE, true, false, true), None);
}

#[test]
fn what_is_there_beside_a_page_stays_as_it_is() {
    let (machine, shape) = machine(true, 40);
    let mut one = One::new(&machine, shape);
    one.set(NEAR + PAGE, (MEMORY + PAGE) | OPEN);
    assert_eq!(one.fill(NEAR + PAGE), Ok(Filled::Mapped));
    // The ARM system has another page there now, and has not told yet: a CPU may have either, but not both.
    one.set(NEAR + PAGE, (MEMORY + 7 * PAGE) | OPEN);
    one.set(NEAR, MEMORY | OPEN);
    one.touch(NEAR);
    assert_eq!(one.reach(NEAR + PAGE), Some(MEMORY + PAGE));
}

#[test]
fn a_page_beside_the_last_one_is_found_by_the_tables_of_its_own_space() {
    let (machine, shape) = machine(true, 40);
    let mut one = One::new(&machine, shape);
    for (space, page) in [(0, 1), (1, 2), (0, 3), (1, 4)] {
        one.enter(space);
        let va = NEAR + page * PAGE;
        one.set(va, (MEMORY + (page + 10) * PAGE) | OPEN | NOT_GLOBAL);
        one.touch(va);
        assert_eq!(one.reach(va), Some(MEMORY + (page + 10) * PAGE));
    }
}

#[test]
fn pages_that_became_a_run_go_with_any_address_of_it() {
    const RUN: u64 = 1 << 52;
    let (machine, shape) = machine(false, 40);
    let mut one = One::new(&machine, shape);
    // Only the second lies where a run would have it, so the first is a mapping of its own.
    let (first, second) = ((MEMORY + 9 * PAGE) | OPEN, (MEMORY + PAGE) | OPEN);
    one.set(NEAR, first);
    one.set(NEAR + PAGE, second);
    one.touch(NEAR);
    one.touch(NEAR + PAGE);
    one.set(NEAR, first | RUN);
    one.set(NEAR + PAGE, second | RUN);
    one.invalidate_here(Op::All);
    one.set(NEAR + PAGE, 0);
    one.invalidate(None, NEAR + 2 * PAGE, PAGE);
    assert_eq!(one.reach(NEAR + PAGE), None);
}

#[test]
fn a_tlbi_for_one_cpu_reaches_the_kernels_half() {
    let (machine, shape) = machine(false, 40);
    let mut one = One::new(&machine, shape);
    one.touch_kernel();
    let range = |va| Op::Range {
        asid: None,
        va,
        len: PAGE,
    };
    for op in [range(KERNEL), Op::All] {
        one.invalidate_here(op);
        assert_eq!(one.reach(KERNEL), Some(MEMORY + 40 * PAGE));
    }
    for op in [range(KERNEL), Op::All] {
        one.touch_kernel();
        one.set(KERNEL, 0);
        one.invalidate_here(range(NEAR));
        assert!(one.reach(KERNEL).is_some(), "nobody spoke of it");
        one.invalidate_here(op);
        assert_eq!(one.reach(KERNEL), None);
    }
}

#[test]
fn a_block_that_became_pages_goes_as_a_whole() {
    let (machine, shape) = machine(false, 40);
    let mut one = One::new(&machine, shape);
    let link = machine.world().guest.table_above(0, NEAR) + (NEAR >> 25) * 8;
    let table = machine.world().tables.insert(link, 0x3_0000_0000 | 0x441);
    one.touch(NEAR);
    one.touch(NEAR + (7 << 21));
    one.set(NEAR, MEMORY | OPEN);
    machine
        .world()
        .tables
        .extend(table.map(|table| (link, table)));
    one.invalidate_here(Op::All);
    assert_eq!(one.reach(NEAR + (7 << 21)), None);
    assert_eq!(one.reach(NEAR), None);
    one.touch(NEAR);
}

#[test]
fn a_tlbi_for_the_middle_of_a_block_finds_that_all_of_it_has_changed() {
    let middle = NEAR + (7 << 21);
    let within = |va, len| Op::Range {
        asid: None,
        va,
        len,
    };
    for op in [Op::All, within(middle, PAGE), within(NEAR + PAGE, 3 << 23)] {
        for same in [true, false] {
            let (machine, shape) = machine(false, 40);
            let mut one = One::new(&machine, shape);
            let link = machine.world().guest.table_above(0, NEAR) + (NEAR >> 25) * 8;
            let block = |at: u64| machine.world().tables.insert(link, at | 0x441);
            block(0x2_0000_0000);
            for n in 0..16 {
                one.touch(NEAR + (n << 21));
            }
            block(if same { 0x2_0000_0000 } else { 0x3_0000_0000 });
            one.invalidate_here(op);
            for n in 0..16 {
                assert_eq!(one.reach(NEAR + (n << 21)).is_some(), same, "{op:?}, {n}");
            }
        }
    }
}

#[test]
fn what_a_block_became_is_looked_at_piece_by_piece() {
    // Its first 2 MiB stay as they were, but by pages now. Of the others some are mapped again, each for itself.
    let piece = |n: u64| NEAR + (n << 21);
    let pa = |va: u64| 0x2_0000_0000 + (va - NEAR);
    let (machine, shape) = machine(false, 40);
    let mut one = One::new(&machine, shape);
    let link = machine.world().guest.table_above(0, NEAR) + (NEAR >> 25) * 8;
    let table = machine.world().tables.insert(link, pa(NEAR) | 0x441);
    for n in 0..16 {
        one.touch(piece(n));
    }
    let pages = [0, 1, 7, 15].map(piece);
    for va in pages {
        one.set(va, pa(va) | OPEN);
    }
    let table = table.expect("a table was there");
    machine.world().tables.insert(link, table);
    // The first touch of one finds pages where the block was, and all of it goes.
    one.invalidate_here(Op::All);
    for n in 0..16 {
        assert_eq!(one.reach(piece(n)), None, "{n}");
    }
    pages.into_iter().for_each(|va| one.touch(va));
    one.set(piece(7), 0);
    one.set(piece(15), (pa(piece(15)) + PAGE) | OPEN);
    one.invalidate_here(Op::All);
    let reached = pages.map(|va| one.reach(va));
    assert_eq!(
        reached,
        [Some(pa(pages[0])), Some(pa(pages[1])), None, None]
    );
}

#[test]
fn a_devices_page_is_mapped_where_it_is_plain_memory() {
    const DEVICE: u64 = 4;
    let (machine, shape) = machine(false, 16);
    let mut one = One::new(&machine, shape);
    for page in 0..64 {
        let pa = MEMORY + page * PAGE;
        one.set(NEAR, pa | OPEN | DEVICE);
        one.invalidate(None, NEAR, PAGE);
        let filled = one.fill(NEAR);
        if is_plain(pa, PAGE) {
            assert_eq!(filled, Ok(Filled::Mapped));
            assert_eq!(one.reach(NEAR), Some(pa));
            // It is as good as any other: a TLBI for this CPU alone finds that nothing has changed.
            one.invalidate_here(Op::All);
            assert_eq!(one.reach(NEAR), Some(pa));
        } else {
            assert!(matches!(filled, Ok(Filled::ByHand(leaf)) if leaf.pa == pa));
            assert_eq!(one.reach(NEAR), None);
        }
    }
}

/// A card has its registers beside its memory, and both are a device's to ARM.
#[test]
fn a_devices_plain_memory_does_not_bring_what_lies_beside_it() {
    const DEVICE: u64 = 4;
    let (machine, shape) = machine(false, 16);
    let mut one = One::new(&machine, shape);
    let page = |plain| {
        let mut all = (0..64).map(|page| MEMORY + page * PAGE);
        all.find(|&pa| is_plain(pa, PAGE) == plain).unwrap()
    };
    let (memory, registers) = (page(true), page(false));
    one.set(NEAR, memory | OPEN | DEVICE);
    one.set(NEAR + PAGE, registers | OPEN | DEVICE);
    one.touch(NEAR);
    assert_eq!(one.reach(NEAR + PAGE), None);
    let filled = one.fill(NEAR + PAGE);
    assert!(matches!(filled, Ok(Filled::ByHand(leaf)) if leaf.pa == registers));
}

#[test]
fn a_walk_to_a_device_that_made_way_for_another_ones_is_told() {
    const DEVICE: u64 = 4;
    let (machine, shape) = machine(false, 40);
    let mut one = One::new(&machine, shape);
    let mut all = (0..64)
        .map(|page| MEMORY + page * PAGE)
        .filter(|&pa| !is_plain(pa, PAGE));
    let (first, second) = (all.next().unwrap(), all.next().unwrap());
    // The two walks have the same place, as they are for the same address.
    for pa in [first, second] {
        one.set(NEAR, pa | OPEN | DEVICE);
        assert!(matches!(one.fill(NEAR), Ok(Filled::ByHand(leaf)) if leaf.pa == pa));
    }
    let went = |pa| regret::needed(Bound::Devices, regret::hash(&[0, pa])).is_known();
    assert_eq!((went(first), went(second)), (regret::ON, false));
}

#[test]
fn with_translation_off_memory_is_mapped_at_its_own_address() {
    let (machine, shape) = machine(false, 16);
    let mut one = One::new(&machine, shape);
    let regime = Regime::new(&Registers {
        pa_bits: 38,
        ..Registers::default()
    })
    .unwrap();
    let key = Key {
        asid: 0,
        table: u64::MAX,
    };
    assert_eq!(one.shadow.enter(&one.on, &regime, key), Ok(()));
    let mut fill = |va| {
        one.shadow
            .fill(&one.on, &regime, va, Access::Write, false, false)
    };
    assert_eq!(fill(MEMORY + 0x5678), Ok(Filled::Mapped));
    assert!(matches!(fill(MEMORY_ENDS + 8), Ok(Filled::ByHand(leaf)) if leaf.pa == MEMORY_ENDS));
    assert_eq!(one.reach(MEMORY + 0x5679), Some(MEMORY + 0x5679));
    assert_eq!(one.reach(MEMORY_ENDS + 8), None);
}

#[test]
fn a_page_that_went_to_make_room_is_gone_from_the_tlb() {
    let (machine, shape) = machine(true, 16);
    let mut one = One::new(&machine, shape);
    // Each lies in another 2 MiB and needs a table of its own.
    for n in 0..16 {
        one.set(NEAR + (n << 21), (MEMORY + n * PAGE) | OPEN | NOT_GLOBAL);
        one.touch(NEAR + (n << 21));
    }
    one.set(NEAR, 0);
    one.invalidate(Some(1), NEAR, PAGE);
    assert_eq!(one.reach(NEAR), None);
}

#[test]
fn nothing_of_the_high_half_comes_back_while_the_space_changes() {
    for seed in 0..200 {
        let (machine, shape) = machine_of(seed, true, 40, 1);
        let mut one = One::new(&machine, shape);
        one.set(PRIVATE + 3 * PAGE, MEMORY | OPEN | NOT_GLOBAL);
        one.touch(PRIVATE + 3 * PAGE);
        for n in 0..2 {
            one.set(KERNEL + n * PAGE, (MEMORY + n * PAGE) | OPEN);
            one.touch(KERNEL + n * PAGE);
        }
        // The CPU loads what it finds into its TLB at every step, while the private page goes.
        machine.world().rates.speculate = 1;
        one.enter(1);
        machine.world().rates.speculate = usize::MAX;
        for n in 0..2 {
            one.set(KERNEL + n * PAGE, 0);
            one.invalidate(None, KERNEL + n * PAGE, PAGE);
            assert_eq!(one.reach(KERNEL + n * PAGE), None);
        }
        assert_eq!(one.reach(PRIVATE + 3 * PAGE), None);
    }
}

#[test]
fn a_set_catches_up_on_the_tlbis_that_concern_it() {
    let range = |asid, va| Op::Range {
        asid,
        va,
        len: 2 * PAGE,
    };
    let [own, others] = [Some(1), Some(3)];
    let tail_of_the_second = Op::Range {
        asid: others,
        va: NEAR + 2 * PAGE - 0x1000,
        len: 0x1000,
    };
    let from_far_below = Op::Range {
        asid: others,
        va: 0,
        len: NEAR + 2 * PAGE,
    };
    // What is left of a page of the space, and of one that ARM calls global.
    for (op, left) in [
        (Op::All, [false; 2]),
        (Op::Space(1), [false; 2]),
        (Op::Space(3), [true; 2]),
        (range(None, NEAR), [false; 2]),
        (range(own, NEAR), [false; 2]),
        (range(others, NEAR), [true, false]),
        (tail_of_the_second, [true, false]),
        (from_far_below, [true, false]),
        (range(None, KERNEL), [true; 2]),
    ] {
        // With both, and each alone, as a set without global pages passes more by.
        for has in [[true, true], [true, false], [false, true]] {
            // Others may come after it, and more than the log holds.
            for others_after in [0, 1, 2, 518] {
                let (machine, shape) = machine(true, 40);
                let mut one = One::new(&machine, shape);
                let entries = [MEMORY | OPEN | NOT_GLOBAL, (MEMORY + PAGE) | OPEN];
                let pages = [NEAR, NEAR + PAGE];
                for n in 0..2 {
                    if has[n] {
                        one.set(pages[n], entries[n]);
                        one.touch(pages[n]);
                    }
                }
                // They have gone from ARM's tables: as long as one is still there, it may come back.
                pages.iter().for_each(|&va| one.set(va, 0));
                one.enter(1);
                one.shadow.invalidate(&one.on, op);
                one.shadow.finish(&one.on, 0);
                for _ in 0..others_after {
                    one.invalidate(others, FAR, PAGE);
                }
                // There and back twice: the second time nothing is new.
                for _ in 0..2 {
                    one.enter(0);
                    let is = pages.map(|va| one.reach(va).is_some());
                    let expected = [0, 1].map(|n| has[n] && left[n]);
                    assert_eq!(is, expected, "{op:?}, {has:?}, {others_after} after it");
                    one.enter(1);
                }
            }
        }
    }
}

#[test]
fn a_set_that_missed_many_tlbis_for_all_spaces_starts_empty() {
    let (machine, shape) = machine(true, 40);
    for missed in 508..518 {
        let mut one = One::new(&machine, shape);
        one.set(NEAR, MEMORY | OPEN | NOT_GLOBAL);
        one.touch(NEAR);
        one.enter(1);
        one.space = 0;
        one.set(NEAR, 0);
        one.invalidate(None, NEAR, PAGE);
        for _ in 0..missed {
            one.invalidate(None, FAR, PAGE);
        }
        one.enter(0);
        assert_eq!(one.reach(NEAR), None, "after {missed}");
        let is_many = missed + 1 > 512;
        assert_eq!(went(&one, Bound::Missed, 0, NEAR), regret::ON && is_many);
        one.shadow.drop_all(&one.on);
    }
}

#[test]
fn no_set_keeps_anything_when_the_log_has_gone_on_too_far() {
    let (machine, shape) = machine_of(1, true, 40, 2);
    for missed in [shape.log - 1, shape.log, 5 * shape.log] {
        let mut one = One::new(&machine, shape);
        // As many as sets follow, which say nothing of what comes.
        for _ in 0..600 {
            one.invalidate(None, FAR, PAGE);
        }
        one.set(NEAR, MEMORY | OPEN | NOT_GLOBAL);
        one.touch(NEAR);
        one.enter(1);
        // Another vCPU does it, and many more, while this one runs nothing.
        one.shadow.sleep(&one.on);
        one.space = 0;
        one.set(NEAR, 0);
        let on = On { cpu: 1, ..one.on };
        let mut other = Shadow::new(&on, shape, 1, Some(RESERVED));
        let space = machine.world().guest.spaces[1];
        assert_eq!(other.enter(&on, &space.regime, space.key), Ok(()));
        for va in core::iter::once(NEAR).chain((0..missed).map(|_| FAR)) {
            let (asid, len) = (Some(1), PAGE);
            other.invalidate(&on, Op::Range { asid, va, len });
            other.finish(&on, 0);
        }
        one.shadow.wake(&one.on);
        one.enter(0);
        assert_eq!(one.reach(NEAR), None, "after {missed}");
        one.shadow.drop_all(&one.on);
    }
}

#[test]
fn a_space_keeps_its_tables_while_another_of_its_asid_is_used() {
    // The first and the third space have the same number.
    let (machine, shape) = machine(true, 40);
    let mut one = One::new(&machine, shape);
    one.set(NEAR, MEMORY | OPEN | NOT_GLOBAL);
    one.touch(NEAR);
    one.enter(2);
    assert_eq!(one.reach(NEAR), None);
    one.enter(0);
    assert_eq!(one.reach(NEAR), Some(MEMORY));
}

/// The ways to write a table: the windows, and by hand.
fn ways() -> impl Iterator<Item = Option<u64>> {
    WINDOWS.into_iter().map(Some).chain([None])
}

#[test]
fn tables_that_nobody_writes_are_not_read_again_and_others_are() {
    for way in ways() {
        for base in [NEAR, KERNEL] {
            for changed in 0..4 {
                let (machine, shape) = machine(true, 60);
                let mut one = One::new(&machine, shape);
                let page = |n: u64| base + n * PAGE;
                for n in 0..4 {
                    one.set(page(n), (MEMORY + n * PAGE) | OPEN);
                    one.touch(page(n));
                }
                // Writing by a window before they are kept leaves a mapping that writes.
                one.write(way, page(7), 0);
                let first = one.look();
                let settled = one.settle();
                // Two tables on the way, and those of the windows.
                assert!(settled + 4 <= first, "{first} words, then {settled}");
                assert_eq!(one.look(), settled);
                // To read a table stops nobody from keeping it.
                let [_, stopped] = machine.world().kept();
                for window in WINDOWS {
                    let table = machine.world().guest.entry_of(0, base);
                    one.invalidate(None, window, PAGE);
                    one.touch(window + (table - TABLES_AT));
                    let mut w = machine.world();
                    let written = w.translate(0, window + (table - TABLES_AT), true, false, true);
                    assert_eq!(written, None, "a store goes through unseen");
                }
                assert_eq!(machine.world().kept()[1], stopped);
                let settled = one.settle();
                for round in 0..3 {
                    let faults = one.write(way, page(changed), 0);
                    assert!(faults > 0 || way.is_none(), "nobody asked before a store");
                    assert_eq!(one.reach(page(changed)), Some(MEMORY + changed * PAGE));
                    assert!(one.look() > settled, "round {round}");
                    for n in 0..4 {
                        let there = (n != changed).then_some(MEMORY + n * PAGE);
                        assert_eq!(one.reach(page(n)), there, "{way:x?}, {n}, round {round}");
                    }
                    // Not twice in a row, or it would be let go.
                    one.look();
                    one.write(way, page(changed), (MEMORY + changed * PAGE) | OPEN);
                    one.touch(page(changed));
                    one.look();
                    assert_eq!(one.settle(), settled, "round {round}");
                }
            }
        }
    }
}

/// A program goes on in the same tables behind a change of TCR, for which the monitor drops all: here that the top byte of an
/// address counts.
#[test]
fn a_program_has_its_list_again_behind_a_change_of_tcr() {
    let settled = [false, true].map(|changes| {
        let (machine, shape) = machine(true, 60);
        let mut one = One::new(&machine, shape);
        if changes {
            let low = &mut machine.world().guest.spaces[0].regime.low;
            low.as_mut().unwrap().tagged ^= true;
        }
        one.shadow.drop_all(&one.on);
        one.enter(0);
        for n in 0..4 {
            let va = NEAR + n * (2 << 20);
            one.set(va, (MEMORY + n * PAGE) | OPEN);
            one.touch(va);
        }
        one.settle();
        let before = machine.world().steps;
        one.look();
        machine.world().steps - before
    });
    assert_eq!(settled[0], settled[1]);
}

/// The kernel moves a table of the last level, or a block, by the entry above it.
#[test]
fn what_is_written_above_the_last_level_is_found_too() {
    let link = |machine: &Machine, va: u64| {
        let beside = if va == WINDOWS[0] { KERNEL } else { va };
        machine.world().guest.table_above(0, beside) + (va >> 25 & 0x7ff) * 8
    };
    let own = PRIVATE + 3 * PAGE;
    for way in ways() {
        // The last one is below other tables from the first on than what is there before it.
        for (before, va) in [(None, KERNEL), (None, WINDOWS[0]), (Some(KERNEL), own)] {
            let (machine, shape) = machine(true, 60);
            let mut one = One::new(&machine, shape);
            one.set(KERNEL, MEMORY | OPEN);
            one.set(own, MEMORY | OPEN | NOT_GLOBAL);
            before.into_iter().for_each(|va| one.touch(va));
            // As nothing is there yet, nothing is known of the tables that what comes goes by.
            one.look();
            one.touch(va);
            // Writing by a window before they are kept leaves a mapping that writes.
            one.write(way, KERNEL, MEMORY | OPEN);
            one.settle();
            if way.is_none_or(|window| window == WINDOWS[0]) {
                assert_eq!(one.look(), 0, "{way:x?}, {va:#x}");
            }
            for round in 0..3 {
                let (at, before) = (link(&machine, va), one.reach(va));
                assert!(before.is_some(), "{way:x?}, {va:#x}, round {round}");
                let old = machine.world().tables[&at];
                let new = if va != WINDOWS[0] {
                    SPARE_TABLE | 3
                } else {
                    0x3_0000_0401
                };
                one.write_at(way, at, new);
                one.look();
                assert_eq!(one.reach(va), None, "{way:x?}, {va:#x}, round {round}");
                one.write_at(way, at, old);
                one.look();
                one.touch(va);
                assert_eq!(one.reach(va), before);
                one.settle();
            }
        }
    }
}

/// One table of ARM's is for 16 x86 ones, and each 4 KiB of it for four of them.
#[test]
fn a_store_is_found_in_each_part_of_a_table() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    let all = [0, 3, 4, 7, 8, 11, 12, 15].map(|n| KERNEL + n * (2 << 20));
    for va in all {
        one.set(va, MEMORY | OPEN);
        one.touch(va);
    }
    one.settle();
    assert_eq!(one.look(), 0);
    for (n, &va) in all.iter().enumerate() {
        one.write(None, va, 0);
        one.look();
        let there = all.map(|va| one.reach(va).is_some());
        assert_eq!(there, core::array::from_fn(|other| other > n));
        one.settle();
    }
}

/// The kernel has a table of the last level in place of another, and nobody has written to either for long.
#[test]
fn a_table_in_place_of_another_is_compared_though_nobody_wrote_to_it() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    let at = |va: u64| machine.world().guest.table_above(0, KERNEL) + (va >> 25 & 0x7ff) * 8;
    let other = KERNEL + (5 << 25);
    one.set(KERNEL, MEMORY | OPEN);
    let link = (at(other), SPARE_TABLE | 3);
    let page = (SPARE_TABLE, (MEMORY + 5 * PAGE) | OPEN);
    machine.world().tables.extend([link, page]);
    one.touch(KERNEL);
    one.touch(other);
    one.settle();
    one.write_at(None, at(KERNEL), SPARE_TABLE | 3);
    one.look();
    assert_eq!(one.reach(KERNEL), None);
    assert_eq!(one.reach(other), Some(MEMORY + 5 * PAGE));
}

/// The tables that a register leads to are other ones for a while, and what comes then is made from those.
#[test]
fn what_other_tables_of_the_high_half_have_led_to_is_found() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    one.set(KERNEL, MEMORY | OPEN);
    one.touch(KERNEL);
    one.touch(WINDOWS[0]);
    one.settle();
    let Space { key, regime } = machine.world().guest.spaces[0];
    // One page that is all of their tables, as each uses other entries.
    let mut others = regime;
    others.high.as_mut().unwrap().table = SPARE_TABLE;
    let index = |va: u64, bits: u32| SPARE_TABLE + (va >> bits & 0x7ff) * 8;
    let page = KERNEL + 20 * PAGE;
    machine.world().tables.extend([
        (index(KERNEL, 36), SPARE_TABLE | 3),
        (index(KERNEL, 25), SPARE_TABLE | 3),
        (index(page, 14), (MEMORY + 5 * PAGE) | OPEN),
        (index(WINDOWS[0], 25), 0x3_0000_0401),
    ]);
    let second = WINDOWS[0] + (3 << 21);
    assert_eq!(one.shadow.enter(&one.on, &others, key), Ok(()));
    for va in [page, second] {
        let filled = one
            .shadow
            .fill(&one.on, &others, va, Access::Read, false, false);
        assert_eq!(filled, Ok(Filled::Mapped));
        assert!(one.reach(va).is_some());
    }
    assert_eq!(one.shadow.enter(&one.on, &regime, key), Ok(()));
    one.look();
    for va in [page, second] {
        assert_eq!(one.reach(va), None, "{va:#x}");
    }
}

#[test]
fn a_page_that_is_written_all_the_time_costs_no_faults() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    one.set(KERNEL, MEMORY | OPEN);
    one.touch(KERNEL);
    one.settle();
    let entry = |n: u64| (MEMORY + (n & 3) * PAGE) | OPEN;
    let faults: Vec<usize> = (1..40)
        .map(|n| {
            let faults = one.write(Some(WINDOWS[0]), KERNEL, entry(n));
            one.invalidate_here(Op::All);
            assert_eq!(one.reach(KERNEL), None);
            one.touch(KERNEL);
            faults
        })
        .collect();
    assert!(faults.iter().sum::<usize>() < 8, "{faults:?}");
}

#[test]
fn tables_that_were_not_in_use_may_not_write_unseen_either() {
    let low = WINDOWS[2];
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    one.set(KERNEL, MEMORY | OPEN);
    one.touch(KERNEL);
    // This space writes there now, and another one is used while the page comes to be kept.
    one.enter(1);
    one.write(Some(low), KERNEL + PAGE, 0);
    one.enter(0);
    one.settle();
    for _ in 0..3 {
        one.enter(1);
        assert!(one.write(Some(low), KERNEL, 0) > 0);
        // The mapping that writes stays behind once more.
        one.enter(0);
        one.look();
        assert_eq!(one.reach(KERNEL), None);
        one.set(KERNEL, MEMORY | OPEN);
        one.touch(KERNEL);
        one.settle();
    }
}

impl One<'_> {
    /// How many vCPUs keep the page with ARM's entry for `KERNEL`. No mapping writes there then, in whichever tables are in use.
    fn keepers(&self) -> u64 {
        let mut w = self.on.machine.world();
        let at = w.guest.entry_of(0, KERNEL);
        // The CPU loads into its TLB whatever its tables have by now.
        let writes = WINDOWS.map(|window| {
            let va = window + (at - TABLES_AT);
            w.translate(0, va, true, false, true).is_some()
        });
        let keepers = w.keepers(at);
        assert!(
            keepers == 0 || writes == [false; 3],
            "a store goes through unseen"
        );
        keepers
    }

    /// How many `TLBI`s of all it takes until it is kept.
    fn until_kept(&mut self) -> u32 {
        for looks in 0..200 {
            if self.keepers() == 1 {
                return looks;
            }
            self.look();
        }
        panic!("it is never kept")
    }
}

/// While the vCPU goes through its tables for mappings that write to some pages, a table at a time, anything may happen.
#[test]
fn a_store_is_found_whatever_came_between_two_looks_at_the_tables() {
    let low = WINDOWS[2];
    let entry = MEMORY | OPEN;
    type Act = fn(&mut One<'_>);
    let acts: [Act; 12] = [
        |one| {
            one.write(Some(WINDOWS[0]), KERNEL + PAGE, 0);
        },
        |one| {
            one.write(Some(WINDOWS[1]), KERNEL + PAGE, 0);
        },
        |one| {
            one.write(Some(WINDOWS[2]), KERNEL + PAGE, 0);
        },
        |one| {
            one.write(None, KERNEL + PAGE, 0);
        },
        // The next tables in use have a mapping that writes too, from before or from now.
        |one| {
            one.enter(1);
            one.write(Some(WINDOWS[2]), KERNEL + PAGE, 0);
        },
        |one| {
            one.write(Some(WINDOWS[2]), KERNEL + PAGE, 0);
            one.enter(1);
        },
        // All tables go, those that all spaces have, or those of the first one.
        |one| {
            one.shadow.drop_all(&one.on);
            one.write(Some(WINDOWS[0]), KERNEL + PAGE, 0);
            one.write(Some(WINDOWS[2]), KERNEL + PAGE, 0);
        },
        |one| {
            one.invalidate(None, !0 << 47, 1 << 47);
            one.shadow.invalidate(&one.on, Op::All);
            one.shadow.finish(&one.on, 0);
            one.write(Some(WINDOWS[1]), KERNEL + PAGE, 0);
        },
        |one| {
            // There is room for three, and the third space has no window of its own.
            for space in [2, 3, 1, 2, 0] {
                one.enter(space);
                let window = if space == 2 { 0 } else { 2 };
                one.write(Some(WINDOWS[window]), KERNEL + PAGE, 0);
            }
        },
        |one| {
            one.shadow.sleep(&one.on);
            one.shadow.wake(&one.on);
        },
        // What was written is still open when the next tables have been gone through, which may have been the last. The CPU asks, as its TLB
        // has forgotten that it may write there.
        |one| {
            one.on.forget_all();
            one.write(Some(WINDOWS[0]), KERNEL + PAGE, 0);
            one.enter(1);
        },
        |one| {
            one.on.forget_all();
            one.write(Some(WINDOWS[1]), KERNEL + PAGE, 0);
            one.shadow.sleep(&one.on);
            one.shadow.wake(&one.on);
        },
    ];
    for (n, act) in acts.iter().enumerate() {
        for place in 0.. {
            let (machine, mut shape) = machine(true, 60);
            shape.slice = 1;
            let mut one = One::new(&machine, shape);
            one.set(KERNEL, entry);
            // Mappings that write, in each of the tables.
            for space in [1, 0] {
                one.enter(space);
                one.touch(KERNEL);
                for window in WINDOWS {
                    one.write(Some(window), KERNEL + PAGE, 0);
                }
            }
            for _ in 0..place {
                one.look();
            }
            if one.keepers() == 1 {
                assert!(place > 8, "it was over after {place}");
                break;
            }
            act(&mut one);
            one.keepers();
            for space in [0, 1, 0] {
                // Nobody asks for it unless there is something from it.
                one.touch(KERNEL);
                one.until_kept();
                one.enter(space);
                one.keepers();
                one.touch(KERNEL);
                one.until_kept();
                for window in [WINDOWS[0], low] {
                    let faults = one.write(Some(window), KERNEL, 0);
                    assert!(faults > 0, "{n} at {place}: nobody asked before a store");
                    one.look();
                    assert_eq!(one.reach(KERNEL), None, "{n} at {place}");
                    one.set(KERNEL, entry);
                    one.touch(KERNEL);
                    one.until_kept();
                    one.look();
                }
            }
        }
    }
}

/// While the vCPU goes through its tables for another page, one that is kept already is written, by a mapping that may be gone through
/// before or after that. Nobody may say then that it is kept while the TLB still lets it be written.
#[test]
fn a_page_that_is_kept_is_written_while_another_comes_to_be() {
    // What comes behind the store: a `TLBI` of all, or a change of space, for which others keep pages again.
    for (way, goes) in (0..3).flat_map(|way| [(way, false), (way, true)]) {
        let mut met = 0;
        for place in 0..60 {
            let (machine, mut shape) = machine(true, 60);
            shape.slice = 1;
            let mut one = One::new(&machine, shape);
            let library = TABLES_AT + 40 * PAGE;
            for space in [0, 1] {
                let link = link_of(&machine, space);
                let library = [(link, library | 3), (library, MEMORY | GLOBAL)];
                machine.world().tables.extend(library);
            }
            one.set(KERNEL, MEMORY | OPEN);
            one.touch(KERNEL);
            for window in WINDOWS {
                one.write(Some(window), KERNEL + PAGE, 0);
            }
            one.until_kept();
            // The table of the library is the other page.
            one.touch(COMMON);
            for _ in 0..place {
                one.look();
            }
            met += u32::from(machine.world().keepers(library) == 0);
            for _ in 0..3 {
                one.write(Some(WINDOWS[way]), KERNEL + PAGE, 0);
                one.invalidate(Some(ENDED), COMMON, 1 << 25);
                if goes {
                    one.enter(1);
                    one.keepers();
                    one.touch(COMMON);
                    one.enter(0);
                } else {
                    one.look();
                }
                one.keepers();
            }
            for _ in 0..60 {
                one.look();
                one.keepers();
            }
        }
        assert!(met > 10, "it is under way at {met} places");
    }
}

/// To watch a table takes a look at all of ours. If the kernel writes to it all the time, that is for nothing.
#[test]
fn a_page_that_is_written_all_the_time_is_watched_ever_more_seldom() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    one.set(KERNEL, MEMORY | OPEN);
    one.touch(KERNEL);
    let faults = (0..1000).map(|_| {
        // What it says is the same as before.
        let faults = one.write(Some(WINDOWS[0]), KERNEL, MEMORY | OPEN);
        one.look();
        faults
    });
    let faults: usize = faults.sum();
    assert!((4..30).contains(&faults), "{faults}");
    // Not written any more, it is watched again.
    for _ in 0..4000 {
        one.look();
    }
    assert_eq!(one.keepers(), 1);
}

/// The kernel gets another table of the last level, the `n`th. Where it is, and what it is for.
fn another_table(machine: &Machine, n: u64) -> (u64, u64) {
    let (table, va) = (TABLES_AT + (40 + n) * PAGE, KERNEL + ((100 + n) << 25));
    let mut w = machine.world();
    let is_free = |at: u64| !w.tables.contains_key(&at);
    assert!(
        (table..table + PAGE).step_by(8).all(is_free),
        "it is in use"
    );
    let link = w.guest.table_above(0, KERNEL) + (va >> 25 & 0x7ff) * 8;
    w.tables.insert(link, table | 3);
    (table, va)
}

/// Such a page is let go for a while, and what writes to it meanwhile may not do so once it is watched again.
#[test]
fn a_page_that_was_written_all_the_time_has_no_mapping_left_that_writes() {
    let ways = [0, 2, 5, 7].map(|aliases| [(aliases, false), (aliases, true)]);
    for (aliases, has_low) in ways.into_iter().flatten() {
        let how = format!("{aliases} aliases, by the low half: {has_low}");
        let (machine, mut shape) = machine(true, 100);
        shape.slice = 1;
        let mut one = One::new(&machine, shape);
        // Two tables that are written. The kernel has them in its windows to all, and at pages of their own that lead now to the one and now
        // to the other.
        let first = machine.world().guest.entry_of(0, KERNEL);
        let (second, second_va) = another_table(&machine, 0);
        let tables = [first, second];
        let alias = |n: u64| KERNEL + (100 + n) * PAGE;
        let leads_to = |n: u64, turn: u64| usize::from((n + turn).is_multiple_of(3));
        let lead = |one: &One<'_>, turn: u64| {
            for n in 0..aliases {
                let table = tables[leads_to(n, turn)] / PAGE * PAGE;
                one.set(alias(n), table | OPEN);
            }
        };
        let windows = &WINDOWS[..if has_low { 3 } else { 2 }];
        lead(&one, 0);
        machine
            .world()
            .tables
            .extend([(first, MEMORY | OPEN), (second, MEMORY | OPEN)]);
        let (mut turn, mut kept, mut others) = (0, [0; 2], vec![KERNEL, second_va]);
        for round in 0..600 {
            // Twice in a row now and then, by all or by some of them, so that others come while it is let go. And once more by all when the
            // same addresses have come to lie in other tables of ours.
            let comes = |n: u64| match round % 50 {
                0 | 1 => round < 100 || (n + round / 50) % 3 == round % 2,
                when => when == 12 || when == 36,
            };
            // The second one oftener, so that their times are over at different rounds.
            if matches!(round % 50, 30 | 31) {
                one.write_at(Some(windows[0]), second, MEMORY | OPEN);
            }
            for (_, &window) in (0..).zip(windows).filter(|&(n, _)| comes(n)) {
                for at in tables {
                    one.write_at(Some(window), at, MEMORY | OPEN);
                }
            }
            for n in (0..aliases).filter(|&n| comes(n + 3)) {
                let at = tables[leads_to(n, turn)];
                let window = alias(n) - (at / PAGE * PAGE - TABLES_AT);
                one.write_at(Some(window), at, MEMORY | OPEN);
            }
            match round % 50 {
                // Another program for a while. What the first one has in the low half is out of reach then.
                14 if round % 100 == 64 => one.enter(1),
                40 if round % 100 == 90 => one.enter(0),
                5 | 20 | 33 => {
                    turn += 1;
                    lead(&one, turn);
                    one.invalidate(None, KERNEL, 1 << 25);
                }
                // One more table comes, and to watch it the vCPU goes through all of its own, one at a time. That is under way when
                // the time of the two is over, but not always, as it withholds what was forgotten too.
                2 if round % 100 == 2 => {
                    let (table, va) = another_table(&machine, 1 + round / 50);
                    machine.world().tables.insert(table, MEMORY | OPEN);
                    others.push(va);
                }
                // All of the high half has to come again, in another order.
                7 => {
                    one.invalidate(None, !0 << 47, 1 << 47);
                    others.rotate_left(1);
                }
                _ => {}
            }
            machine.world().steps = 0;
            others.iter().for_each(|&va| one.touch(va));
            one.look();
            // The CPU loads into its TLB whatever its tables have by now.
            let mut w = machine.world();
            let mut reached = Vec::new();
            for place in [
                0,
                second / PAGE * PAGE - TABLES_AT,
                first / PAGE * PAGE - TABLES_AT,
            ] {
                reached.extend(windows.iter().map(|window| window + place));
            }
            reached.extend((0..aliases).map(alias));
            let part = first % PAGE;
            assert_eq!(second % PAGE, part, "both in the same part of a page");
            let reached: Vec<_> = (reached.into_iter())
                .filter_map(|page| w.translate(0, page + part, true, false, true))
                .collect();
            for (table, kept) in tables.iter().zip(&mut kept) {
                let is_kept = w.keepers(*table) == 1;
                let writes = reached.contains(&(table + MEMORY_MOVED));
                assert!(
                    !is_kept || !writes,
                    "{how}, round {round}: a store goes unseen"
                );
                *kept += u32::from(is_kept);
            }
        }
        assert!(
            kept.iter().all(|&rounds| rounds > 100),
            "{how}: kept in {kept:?}"
        );
    }
}

/// There is a place for 32 such pages. One that gives way to another may still be written.
#[test]
fn more_pages_are_written_all_the_time_than_are_noted() {
    let (machine, shape) = machine(true, 100);
    let mut one = One::new(&machine, shape);
    // Tables of the kernel's side by side, of which each takes four pages.
    let mut pages = Vec::new();
    for n in 0..9 {
        let (table, va) = another_table(&machine, n);
        for part in 0..4 {
            let at = table + (part << 12);
            machine.world().tables.insert(at, MEMORY | OPEN);
            one.touch(va + part * 512 * PAGE);
            pages.push(at);
        }
    }
    let look = |one: &mut One<'_>| {
        machine.world().steps = 0;
        one.look();
        let mut w = machine.world();
        for &at in &pages {
            let writes = |to: u64| w.translate(0, to, true, false, true).is_some();
            let writes = WINDOWS[..2]
                .iter()
                .map(|window| window + (at - TABLES_AT))
                .any(writes);
            assert!(w.keepers(at) == 0 || !writes, "{at:x} is written unseen");
        }
    };
    let are_kept = || pages.iter().all(|&at| machine.world().keepers(at) == 1);
    for _ in 0..200 {
        look(&mut one);
    }
    assert!(are_kept());
    // Each time one is let go it is for longer, so in the end all are at once. They come by another window then.
    for round in 0..12 {
        for some in pages.chunks(12) {
            for _ in 0..2 {
                for &at in some {
                    one.write_at(Some(WINDOWS[round / 9]), at, MEMORY | OPEN);
                }
                look(&mut one);
            }
        }
    }
    for _ in 0..10_000 {
        look(&mut one);
    }
    assert!(are_kept());
}

#[test]
fn a_page_is_watched_once_the_looks_at_it_cost_as_much() {
    let looks = [0, 14].map(|tables| {
        let (machine, shape) = machine(true, 60);
        let mut one = One::new(&machine, shape);
        for n in 0..tables * 128 {
            one.set(NEAR + n * PAGE, MEMORY | OPEN);
            one.touch(NEAR + n * PAGE);
        }
        one.touch(WINDOWS[0]);
        // The first time it isn't known yet what it costs.
        one.settle();
        one.settle();
        one.set(KERNEL, MEMORY | OPEN);
        one.touch(KERNEL);
        one.until_kept()
    });
    // Each of those tables has 64 lines and a word that says so, and one look goes by some 128.
    assert!(looks[0] < 6 && (7..14).contains(&looks[1]), "{looks:?}");
}

#[test]
fn what_comes_from_another_table_meanwhile_is_compared() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    one.set(NEAR, MEMORY | OPEN);
    one.touch(NEAR);
    one.settle();
    // For a moment another table is there, or this one with a right less, and a page is touched just then. All
    // of that is above the tables that are kept.
    let link = machine.world().guest.table_above(0, NEAR) + (NEAR >> 25) * 8;
    let table = machine.world().tables[&link];
    machine
        .world()
        .tables
        .insert(SPARE_TABLE + 8, (MEMORY + 9 * PAGE) | OPEN);
    one.set(NEAR + PAGE, (MEMORY + PAGE) | OPEN);
    one.settle();
    for (other, reached) in [
        (SPARE_TABLE | 3, MEMORY + 9 * PAGE),
        (table | 1 << 62, MEMORY + PAGE),
    ] {
        machine.world().tables.insert(link, other);
        one.touch(NEAR + PAGE);
        assert_eq!(one.reach(NEAR + PAGE), Some(reached));
        machine.world().tables.insert(link, table);
        one.look();
        assert_eq!(one.reach(NEAR + PAGE), None);
        assert_eq!(one.reach(NEAR), Some(MEMORY));
        one.settle();
    }
}

/// The kernel's window to all tables, a block of 32 MiB, once one of its pages has been written while others are
/// kept. That page is in the window's first 2 MiB, which are pages in x86 now.
fn with_a_split_block(then: impl Fn(&mut One<'_>, &Machine, u64)) {
    for touched in [&[][..], &[1, 5]] {
        let (machine, shape) = machine(true, 60);
        let mut one = One::new(&machine, shape);
        let window = WINDOWS[0];
        one.set(KERNEL, MEMORY | OPEN);
        one.touch(KERNEL);
        one.write(Some(window), KERNEL, MEMORY | OPEN);
        for n in touched {
            one.touch(window + (n << 21));
        }
        one.settle();
        assert_eq!(one.write(Some(window), KERNEL, MEMORY | OPEN), 1);
        let link = machine.world().guest.table_above(0, KERNEL) + (window >> 25 & 0x7ff) * 8;
        then(&mut one, &machine, link);
    }
}

#[test]
fn what_lies_beside_a_table_in_a_block_is_written_without_a_fault() {
    with_a_split_block(|one, _, _| {
        for round in 0..3 {
            for va in [WINDOWS[0] + (1 << 20), WINDOWS[0] + (2 << 21) - 8] {
                let mut w = one.on.machine.world();
                let reached = w.translate(0, va, true, false, true);
                assert!(reached.is_some(), "{va:#x}, round {round}");
            }
            one.look();
            // The table itself is kept again, and can still be read.
            assert_eq!(one.write(Some(WINDOWS[0]), KERNEL, MEMORY | OPEN), 1);
            one.look();
            let table = one.on.machine.world().guest.entry_of(0, KERNEL);
            assert_eq!(one.reach(WINDOWS[0] + (table - TABLES_AT)), Some(table));
            one.settle();
        }
    });
}

#[test]
fn a_split_block_goes_as_a_whole_too() {
    let window = WINDOWS[0];
    let everywhere = || (0..16).flat_map(|n| [window + (n << 21), window + (n << 21) + 0x12_3456]);
    let range = |va, len| Op::Range {
        asid: None,
        va,
        len,
    };
    for op in [
        Op::All,
        range(window + 5 * PAGE, PAGE),
        range(window + (5 << 21), PAGE),
    ] {
        with_a_split_block(|one, machine, link| {
            // What ARM still says stays.
            one.invalidate_here(op);
            assert_eq!(one.reach(window), Some(TABLES_AT));
            let block = machine.world().tables[&link];
            one.write_at(None, link, 0x3_0000_0401);
            one.invalidate_here(op);
            for va in everywhere() {
                assert_eq!(one.reach(va), None, "{op:?}, {va:#x}");
            }
            one.write_at(None, link, block);
        });
        with_a_split_block(|one, _, _| {
            one.shadow.invalidate(&one.on, op);
            one.shadow.finish(&one.on, 0);
            for va in everywhere() {
                assert_eq!(one.reach(va), None, "{op:?}, {va:#x}");
            }
        });
    }
}

#[test]
fn pages_where_a_split_block_was_replace_all_of_it() {
    with_a_split_block(|one, machine, link| {
        let window = WINDOWS[0];
        let mut w = machine.world();
        w.tables.insert(link, SPARE_TABLE | 3);
        w.tables.insert(SPARE_TABLE + 9 * 8, MEMORY | OPEN);
        drop(w);
        one.touch(window + 9 * PAGE);
        assert_eq!(one.reach(window + 9 * PAGE), Some(MEMORY));
        for va in [window, window + (1 << 21), window + (5 << 21)] {
            assert_eq!(one.reach(va), None);
        }
    });
}

/// Each time that a block was written after a `TLBI` it got a new table, and the one before stayed where nobody found it. So it is with a
/// table that a block comes in place of. At some time these were all that there is, and then other pages had to go for them.
#[test]
fn a_block_takes_no_more_tables_for_coming_and_going_often() {
    const ROUNDS: usize = 150;
    let page_beside = 9 * PAGE;
    // The kernel writes to a table through the window, whose entry of ARM's is `link`.
    let store = |one: &mut One<'_>, window| {
        one.write(Some(window), KERNEL, MEMORY | OPEN);
    };
    type Round<'a> = &'a dyn Fn(&mut One<'_>, u64, u64, usize);
    let ways: [(&str, Round<'_>); 5] = [
        ("a TLBI for all vCPUs", &|one, window, _, _| {
            store(one, window);
            one.invalidate(None, window + page_beside, PAGE);
        }),
        (
            "a TLBI while another set is in use",
            &|one, window, _, _| {
                store(one, window);
                one.enter(1);
                one.invalidate(None, window + page_beside, PAGE);
                one.enter(0);
            },
        ),
        ("a TLBI for this vCPU alone", &|one, window, link, round| {
            store(one, window);
            let old = one.on.machine.world().tables[&link];
            one.write_at(None, link, old ^ 0x40);
            if round.is_multiple_of(2) {
                one.enter(1);
            }
            let range = Op::Range {
                asid: None,
                va: window,
                len: PAGE,
            };
            one.invalidate_here(range);
            one.enter(0);
        }),
        ("a block with other rights", &|one, window, link, _| {
            store(one, window);
            one.settle();
            let old = one.on.machine.world().tables[&link];
            one.write_at(None, link, old ^ 0x40);
            store(one, window);
        }),
        ("a block where pages were", &|one, window, link, _| {
            let block = one.on.machine.world().tables[&link];
            one.write_at(None, link, SPARE_TABLE | 3);
            one.touch(window + page_beside);
            one.write_at(None, link, block);
            one.touch(window + (3 << 21));
        }),
    ];
    for (name, round) in ways {
        for window in [WINDOWS[0], WINDOWS[2]] {
            let (machine, shape) = machine(true, 60);
            let mut one = One::new(&machine, shape);
            // What has to go if there is no room.
            one.set(NEAR, MEMORY | OPEN | NOT_GLOBAL);
            one.touch(NEAR);
            one.set(KERNEL, MEMORY | OPEN);
            one.touch(KERNEL);
            one.settle();
            let link = {
                let mut w = machine.world();
                w.tables
                    .insert(SPARE_TABLE + page_beside / PAGE * 8, MEMORY | OPEN);
                let above = if window == WINDOWS[0] { KERNEL } else { NEAR };
                w.guest.table_above(0, above) + (window >> 25 & 0x7ff) * 8
            };
            for n in 0..ROUNDS {
                machine.world().steps = 0;
                round(&mut one, window, link, n);
            }
            // This takes a table of each level. A block does without its own if there is none.
            one.set(FAR, MEMORY | OPEN | NOT_GLOBAL);
            one.touch(FAR);
            assert_eq!(one.reach(NEAR), Some(MEMORY), "{name}, {window:#x}");
            assert_eq!(machine.world().given_up, 0, "{name}, {window:#x}");
        }
    }
}

/// A CPU keeps where a table is for each program by itself, and forgets that for the one it runs alone when a page is dropped. A table of
/// the kernel's that a block comes in place of may be known to it for another program.
#[test]
fn a_table_that_a_block_came_in_place_of_is_found_by_no_program_once_it_is_another() {
    let (beside, next) = (9 * PAGE, 10 * PAGE);
    // The CPU doesn't always begin where it could.
    for chance in 0..40 {
        let (machine, shape) = machine(true, 60);
        for _ in 0..chance {
            machine.world().random.below(2);
        }
        let mut one = One::new(&machine, shape);
        one.touch_kernel();
        let link = machine.world().guest.table_above(0, KERNEL) + (WINDOWS[0] >> 25 & 0x7ff) * 8;
        let block = machine.world().tables[&link];
        let entry = SPARE_TABLE + beside / PAGE * 8;
        machine.world().tables.insert(entry, MEMORY | OPEN);
        one.write_at(None, link, SPARE_TABLE | 3);
        one.invalidate(None, WINDOWS[0], 32 << 20);
        // The other program is the last to have come to it.
        one.enter(1);
        one.touch(WINDOWS[0] + beside);
        one.enter(0);
        one.write_at(None, link, block);
        // Without a load, whose translation would be there for both programs.
        assert_eq!(one.fill(WINDOWS[0] + (1 << 20)), Ok(Filled::Mapped));
        // This takes the table that is free now.
        let new = KERNEL + (2 << 20) + next;
        one.set(new, (MEMORY + PAGE) | OPEN);
        one.touch(new);
        one.enter(1);
        let reached = one.reach(WINDOWS[0] + next);
        let right = [None, Some(TABLES_AT + next)];
        assert!(right.contains(&reached), "{chance}: {reached:x?}");
    }
}

/// A CPU may fault at a page that is there by now, and what is there then stays.
#[test]
fn a_split_block_keeps_its_table_when_a_page_of_it_faults_once_more() {
    for access in [Access::Read, Access::Write] {
        with_a_split_block(|one, machine, _| {
            let regime = machine.world().guest.spaces[0].regime;
            for va in [WINDOWS[0], WINDOWS[0] + (1 << 20)] {
                let filled = one.shadow.fill(&one.on, &regime, va, access, false, false);
                assert_eq!(filled, Ok(Filled::Mapped));
                // The next table is another one.
                one.set(FAR, MEMORY | OPEN | NOT_GLOBAL);
                one.touch(FAR);
                one.set(PRIVATE + 3 * PAGE, MEMORY | OPEN);
                one.touch(PRIVATE + 3 * PAGE);
                assert_eq!(one.reach(va), Some(TABLES_AT + va - WINDOWS[0]));
            }
        });
    }
}

/// A pass goes from one frame to the next, and a block goes meanwhile whose table it stands at. All tables behind that have to have their
/// turn, or a page counts as kept that one of them writes to.
#[test]
fn a_pass_finds_all_tables_though_the_one_that_it_stands_at_goes() {
    for looks in 0..40 {
        let (machine, mut shape) = machine(true, 60);
        shape.slice = 1;
        let mut one = One::new(&machine, shape);
        let look_often = |one: &mut One<'_>| {
            for _ in 0..300 {
                machine.world().steps = 0;
                one.look();
            }
        };
        let page = PRIVATE + 3 * PAGE;
        one.set(KERNEL, MEMORY | OPEN);
        one.set(page, MEMORY | OPEN);
        // The oldest table of the last level writes to what is to be kept in the end, the next one is a block's.
        one.write(Some(WINDOWS[1]), page, MEMORY | OPEN);
        one.touch(KERNEL);
        look_often(&mut one);
        one.write(Some(WINDOWS[0]), KERNEL, MEMORY | OPEN);
        one.touch(page);
        for _ in 0..looks {
            one.look();
        }
        one.invalidate(None, WINDOWS[0], PAGE);
        // No longer than until it is kept: the next pass would withhold what this one has missed.
        let its_entry = machine.world().guest.entry_of(0, page);
        while machine.world().keepers(its_entry) == 0 {
            machine.world().steps = 0;
            one.look();
        }
        one.write(Some(WINDOWS[1]), page, (MEMORY + PAGE) | OPEN);
        one.look();
        assert_ne!(one.reach(page), Some(MEMORY), "after {looks}");
    }
}

/// Where the kernel has pages by [`LONELY_TABLE`], once its entry leads there.
const LONELY: u64 = KERNEL + (5 << 25);
/// What no table has: a text.
const TEXT: u64 = 0x7478_6574_7478_6575;

/// The entry that leads to [`LONELY_TABLE`].
fn link_of_lonely(one: &One<'_>) -> u64 {
    one.on.machine.world().guest.table_above(0, KERNEL) + (LONELY >> 25 & 0x7ff) * 8
}

/// The first entries of the lonely table's four pages of 4 KiB.
fn lonely_entries() -> impl Iterator<Item = u64> {
    (0..4).map(|n| LONELY_TABLE + n * 4096)
}

/// The lonely table is kept and written, so that its 2 MiB of the window are pages. `one` has the kernel's page and nothing else.
fn use_lonely(one: &mut One<'_>) {
    let link = link_of_lonely(one);
    one.write_at(None, link, LONELY_TABLE | 3);
    for at in lonely_entries() {
        one.write_at(Some(WINDOWS[0]), at, MEMORY | OPEN);
        one.touch(LONELY + (at - LONELY_TABLE) / 8 * PAGE);
    }
    one.settle();
    for at in lonely_entries() {
        one.write_at(Some(WINDOWS[0]), at, MEMORY | OPEN);
    }
}

/// Then a text comes there.
fn leave_lonely(one: &mut One<'_>) {
    one.write_at(None, link_of_lonely(one), 0);
    one.invalidate(None, LONELY, 1 << 25);
    for at in lonely_entries() {
        one.write_at(Some(WINDOWS[0]), at, TEXT);
    }
}

/// Has a pass begin: a table that nobody has asked for yet is found the same some times.
fn begin_a_pass(one: &mut One<'_>) {
    one.set(PRIVATE + 3 * PAGE, MEMORY | OPEN);
    one.touch(PRIVATE + 3 * PAGE);
    one.settle();
}

#[test]
fn a_block_is_whole_again_once_a_pass_has_seen_that_its_tables_are_gone() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    one.touch_kernel();
    use_lonely(&mut one);
    assert_eq!((one.split(), machine.world().keepers(LONELY_TABLE)), (1, 0));
    leave_lonely(&mut one);
    one.settle();
    // Nobody knows yet.
    assert_eq!((one.split(), machine.world().keepers(LONELY_TABLE)), (1, 1));
    begin_a_pass(&mut one);
    assert_eq!((one.split(), machine.world().keepers(LONELY_TABLE)), (0, 0));
    for _ in 0..20 {
        assert_eq!(one.write_at(Some(WINDOWS[0]), LONELY_TABLE, TEXT), 0);
        assert_eq!(one.write_at(Some(WINDOWS[0]), LONELY_TABLE + PAGE, TEXT), 0);
        one.look();
    }
    // And it is a table again.
    use_lonely(&mut one);
    assert_eq!(one.split(), 1);
    one.settle();
    assert_eq!(machine.world().keepers(LONELY_TABLE), 1);
    one.write_at(Some(WINDOWS[0]), LONELY_TABLE, 0);
    one.look();
    assert_eq!(one.reach(LONELY), None);
}

/// The kernel's own table is watched by another block of the window.
#[test]
fn a_block_with_a_table_stays_split_when_another_is_whole_again() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    one.touch_kernel();
    use_lonely(&mut one);
    one.settle();
    one.write(Some(WINDOWS[0]), KERNEL, MEMORY | OPEN);
    leave_lonely(&mut one);
    begin_a_pass(&mut one);
    assert_eq!((one.split(), machine.world().keepers(LONELY_TABLE)), (1, 0));
    for n in 1..6 {
        let page = MEMORY + n * PAGE;
        one.write(Some(WINDOWS[0]), KERNEL, page | OPEN);
        one.look();
        assert!([None, Some(page)].contains(&one.reach(KERNEL)));
        one.touch(KERNEL);
        one.settle();
    }
}

/// The CPU walks from the table that the block had, as it keeps where that is, and by now it is another's.
#[test]
fn a_block_that_is_whole_again_is_found_where_it_was() {
    let (machine, mut shape) = machine(true, 60);
    // The pass, which has the TLB emptied at its end, is far from that yet.
    shape.slice = 8;
    let mut one = One::new(&machine, shape);
    one.touch_kernel();
    use_lonely(&mut one);
    leave_lonely(&mut one);
    let block = LONELY_TABLE & !((2 << 20) - 1);
    let everywhere = || (0..128).map(|n| (n * PAGE, WINDOWS[0] + (block - TABLES_AT) + n * PAGE));
    one.set(PRIVATE + 3 * PAGE, MEMORY | OPEN);
    one.touch(PRIVATE + 3 * PAGE);
    while one.split() != 0 {
        everywhere().for_each(|(_, va)| one.touch(va));
        one.look();
    }
    for (at, va) in everywhere() {
        let new = KERNEL + (2 << 20) + at;
        one.set(new, MEMORY | OPEN);
        one.touch(new);
        assert_eq!(one.reach(va), Some(block + at));
    }
}

/// Not each entry of a table leads to memory.
#[test]
fn a_table_with_blocks_of_a_device_is_watched_for_good() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    one.touch_kernel();
    let above = machine.world().guest.table_above(0, KERNEL);
    // In the first line that has anything, or before it.
    one.write_at(None, above, MEMORY_ENDS | OPEN & !2);
    for n in 0..4 {
        let asked = PRIVATE + (n * 512 + 3) * PAGE;
        one.set(asked, MEMORY | OPEN);
        one.touch(asked);
        one.settle();
        assert_eq!(machine.world().keepers(above), 1);
    }
}

/// Somebody asks for a table that has something else as a pass would take it up, so it is left out. Once it is a table again, whoever compares
/// it counts anew and asks once more: `Watch::found`.
#[test]
fn a_page_that_was_no_table_when_it_was_asked_for_is_asked_for_again() {
    // The text is there for one look, after so many of the table.
    for before in 0..10 {
        let (machine, shape) = machine(true, 60);
        let mut one = One::new(&machine, shape);
        one.touch_kernel();
        one.settle();
        let link = link_of_lonely(&one);
        let is_table = |one: &mut One<'_>, is_one: bool| {
            one.write_at(None, link, if is_one { LONELY_TABLE | 3 } else { 0 });
            for at in lonely_entries() {
                let entry = if is_one { MEMORY | OPEN } else { TEXT };
                one.write_at(Some(WINDOWS[0]), at, entry);
            }
        };
        is_table(&mut one, true);
        one.touch(LONELY);
        for _ in 0..before {
            one.look();
        }
        is_table(&mut one, false);
        one.look();
        is_table(&mut one, true);
        one.touch(LONELY);
        one.settle();
        assert_eq!(machine.world().keepers(LONELY_TABLE), 1, "after {before}");
        one.write_at(Some(WINDOWS[0]), LONELY_TABLE, 0);
        one.look();
        assert_eq!(one.reach(LONELY), None, "after {before}");
    }
}

/// A page is taken out while this vCPU still has an x86 table that was made from it, and is a table again with other entries. For those there is
/// no `TLBI`, as nothing was valid there. Whatever it had before is in reach at no time, and what changes later is found.
#[test]
fn a_page_that_is_a_table_again_brings_back_nothing_that_it_had() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    one.touch_kernel();
    let link = link_of_lonely(&one);
    let mut passes = 0;
    for round in 1..3 {
        let new = |n: u64| (MEMORY + (3 * round + n) * PAGE) | OPEN;
        use_lonely(&mut one);
        leave_lonely(&mut one);
        // A pass for another page of the table each time. The second round takes some, as the block rests.
        while machine.world().keepers(LONELY_TABLE) != 0 {
            let asked = PRIVATE + (passes * 512 + 3) * PAGE;
            passes += 1;
            one.set(asked, MEMORY | OPEN);
            one.touch(asked);
            one.settle();
        }
        // First the entries, then the one that leads to them.
        for at in lonely_entries() {
            one.write_at(Some(WINDOWS[0]), at, new(0));
        }
        one.write_at(None, link, LONELY_TABLE | 3);
        assert_eq!(one.reach(LONELY), None);
        one.touch(LONELY);
        assert_eq!(one.reach(LONELY), Some(new(0) & !(PAGE - 1)));
        for looks in 0..8 {
            let entry = new(1 + looks % 2);
            one.write_at(Some(WINDOWS[0]), LONELY_TABLE, entry);
            one.look();
            assert!([None, Some(entry & !(PAGE - 1))].contains(&one.reach(LONELY)));
            one.touch(LONELY);
            (0..looks).for_each(|_| {
                one.look();
            });
        }
    }
}

/// The kernel has the block elsewhere or with other rights by now, and hasn't told yet.
#[test]
fn a_block_that_arm_has_changed_is_not_made_whole() {
    for change in [0x40, 1 << 25] {
        let (machine, shape) = machine(true, 60);
        let mut one = One::new(&machine, shape);
        one.touch_kernel();
        use_lonely(&mut one);
        leave_lonely(&mut one);
        one.settle();
        let window = WINDOWS[0] + (LONELY_TABLE - TABLES_AT);
        assert_eq!(one.reach(window), Some(LONELY_TABLE));
        // A look goes by the tables above the last level too: the entry changes behind the last one before the block would be whole.
        let link = machine.world().guest.table_above(0, KERNEL) + (WINDOWS[0] >> 25 & 0x7ff) * 8;
        one.set(PRIVATE + 3 * PAGE, MEMORY | OPEN);
        one.touch(PRIVATE + 3 * PAGE);
        let block = machine.world().tables[&link];
        while one.split() != 0 {
            one.write_at(None, link, block ^ change);
            one.look();
            let reached = one.reach(window);
            assert!([None, Some(LONELY_TABLE ^ (change & !0x40))].contains(&reached));
            one.write_at(None, link, block);
            one.look();
            one.write_at(Some(WINDOWS[0]), LONELY_TABLE + PAGE, TEXT);
        }
    }
}

/// A page has a table and something else by turns, and a pass comes each time.
#[test]
fn a_block_that_was_made_whole_too_early_rests_for_longer_each_time() {
    const ROUNDS: usize = 120;
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    one.touch_kernel();
    let (mut wholes, mut last) = (0, 0);
    for _ in 0..ROUNDS {
        machine.world().steps = 0;
        use_lonely(&mut one);
        wholes += usize::from(last == 0 && one.split() == 1);
        leave_lonely(&mut one);
        // So that somebody asks for a page, and a pass begins.
        begin_a_pass(&mut one);
        one.set(PRIVATE + 3 * PAGE, TEXT & !1);
        one.invalidate(None, PRIVATE, 1 << 25);
        one.settle();
        last = one.split();
    }
    assert!(
        (2..ROUNDS / 4).contains(&wholes),
        "{wholes} times in {ROUNDS}"
    );
}

#[test]
fn an_access_by_hand_to_two_pages_stops_keeping_both_however_many_were_written() {
    // How many were written before it since the last `TLBI`.
    for written in 0..18 {
        let (machine, shape) = machine(true, 60);
        let mut one = One::new(&machine, shape);
        // Entries on each of the four pages that a table takes.
        let tables = [NEAR, FAR, KERNEL, PRIVATE, 3 << 25];
        let pages: Vec<u64> = (tables.iter())
            .flat_map(|base| (0..4).map(move |n| base + n * 512 * PAGE))
            .collect();
        for &va in &pages {
            one.set(va, MEMORY | OPEN);
            one.touch(va);
        }
        one.settle();
        let at: Vec<u64> = {
            let w = machine.world();
            let at = pages.iter().map(|&va| w.guest.entry_of(0, va));
            at.collect()
        };
        let keepers = |at| machine.world().keepers(at);
        assert!(at.iter().all(|&at| keepers(at) == 1));
        for &at in &at[..written] {
            let shadow = &mut one.shadow;
            shadow.by_hand_with(&one.on, |shadow, h| shadow.writes(h, at));
            assert_eq!(keepers(at), 0);
        }
        let both = [at[18], at[19]];
        one.shadow.by_hand_with(&one.on, |shadow, h| {
            both.iter().for_each(|&at| shadow.writes(h, at));
            assert_eq!(both.map(keepers), [0; 2], "{written} before it");
        });
    }
}

#[test]
fn what_a_frame_was_compared_with_is_forgotten_when_it_becomes_another_table() {
    // All three have their entries in one table of ARM's, the last two on another page of it than the first.
    let [before, now, beside] = [0, 512, 512 + 128].map(|n| KERNEL + n * PAGE);
    for looks in 0..8 {
        let (machine, shape) = machine(true, 60);
        let mut one = One::new(&machine, shape);
        for va in [before, now, beside] {
            one.set(va, MEMORY | OPEN);
        }
        one.touch(before);
        one.settle();
        // Somebody asks for the second page, and at some time it is kept.
        one.touch(beside);
        for _ in 0..looks {
            one.look();
        }
        // The frame that the first had is the next one to be a table of the last level.
        one.shadow.drop_all(&one.on);
        one.touch(now);
        one.write(None, now, (MEMORY + PAGE) | OPEN);
        one.look();
        assert_eq!(one.reach(now), None, "after {looks}");
    }
}

#[test]
fn a_look_at_a_part_of_a_table_does_not_speak_for_the_rest() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    // What lies in one cache line of ours is looked at together.
    let pages = [KERNEL, KERNEL + 8 * PAGE];
    for va in pages {
        one.set(va, MEMORY | OPEN);
        one.touch(va);
    }
    one.settle();
    one.write(Some(WINDOWS[2]), pages[0], 0);
    // The window is of the low half, so the page is kept again when the space is left, and nothing is compared then.
    one.enter(1);
    one.enter(0);
    one.invalidate_here(Op::Range {
        asid: None,
        va: pages[1],
        len: PAGE,
    });
    assert_eq!(one.reach(pages[1]), Some(MEMORY));
    one.look();
    assert_eq!(pages.map(|va| one.reach(va)), [None, Some(MEMORY)]);
}

#[test]
fn a_block_that_was_written_whole_for_want_of_a_frame_is_kept_again() {
    // With some number of tables there is no frame left for the block's pages.
    for tables in 0..14 {
        let (machine, shape) = machine(true, 16);
        let mut one = One::new(&machine, shape);
        for n in 0..tables {
            one.set(NEAR + (n << 21), MEMORY | OPEN);
        }
        one.set(KERNEL, MEMORY | OPEN);
        one.touch(KERNEL);
        one.settle();
        for round in 0..3 {
            for n in 0..tables {
                one.touch(NEAR + (n << 21));
            }
            one.write(Some(WINDOWS[0]), KERNEL, MEMORY | OPEN);
            one.touch(KERNEL);
            one.settle();
            one.write(Some(WINDOWS[0]), KERNEL, 0);
            one.look();
            let how = format!("{tables} tables, round {round}");
            assert_eq!(one.reach(KERNEL), None, "{how}");
            one.set(KERNEL, MEMORY | OPEN);
        }
    }
}

/// Libraries: pages that all programs have at the same addresses, global ones, by an ARM table of the last level that they share.
const COMMON: u64 = 4 << 25;
/// A page that every space has with the same translation.
const GLOBAL: u64 = OPEN | 1 << 7;
/// The ASID of a program that ends, whose `TLBI`s name all that it had: what is global there goes from every space.
const ENDED: u16 = 0xfff0;

/// One for `each` ASID, or one for all.
fn to_all(machine: &Machine, each: bool, va: u64, len: u64) -> Vec<Op> {
    let mut asids: Vec<Option<u16>> = vec![None];
    if each {
        let w = machine.world();
        asids = w.guest.spaces.iter().map(|s| Some(s.key.asid)).collect();
    }
    let op = |asid| Op::Range { asid, va, len };
    asids.into_iter().map(op).collect()
}

/// Where a space's entry is that leads to the table of [`COMMON`].
fn link_of(machine: &Machine, space: usize) -> u64 {
    machine.world().guest.table_above(space, NEAR) + (COMMON >> 25) * 8
}

#[test]
fn a_tlbi_for_one_asid_takes_nothing_from_others_where_nobody_wrote() {
    let (machine, shape) = machine(true, 80);
    let library = TABLES_AT + 40 * PAGE;
    // Two pages in one 4 KiB of the table, and one in the next.
    let numbers = [0, 300, 700];
    let pages = numbers.map(|n| COMMON + n * PAGE);
    let entries = numbers.map(|n| (MEMORY + n * PAGE) | GLOBAL);
    for (n, entry) in numbers.into_iter().zip(entries) {
        machine.world().tables.insert(library + n * 8, entry);
    }
    let mut one = One::new(&machine, shape);
    for space in [0, 1] {
        let link = link_of(&machine, space);
        machine.world().tables.insert(link, library | 3);
    }
    let there = |one: &One<'_>| pages.map(|va| one.reach(va).is_some());
    let end = |one: &mut One<'_>| one.invalidate(Some(ENDED), COMMON, 1 << 25);
    let settle = |one: &mut One<'_>| {
        // Once somebody has asked for it all CPUs keep the table, and what they find there from then on is known.
        for _ in 0..3 {
            for space in [0, 1] {
                one.enter(space);
                pages.iter().for_each(|&va| one.touch(va));
            }
            end(one);
            one.settle();
        }
        for space in [0, 1] {
            one.enter(space);
            pages.iter().for_each(|&va| one.touch(va));
        }
    };
    settle(&mut one);
    for space in [0, 1, 0] {
        end(&mut one);
        assert_eq!(there(&one), [true; 3]);
        one.enter(space);
        assert_eq!(there(&one), [true; 3], "{space}");
    }
    for (n, way) in (0..).zip(ways()) {
        // One goes, and nothing else, though its neighbour is in the same 4 KiB of the table.
        one.write_at(way, library + numbers[1] * 8, 0);
        end(&mut one);
        assert_eq!(there(&one), [true, false, true], "{n}");
        one.enter(1);
        assert_eq!(there(&one), [true, false, true], "{n}");
        one.write_at(way, library + numbers[1] * 8, entries[1]);
        one.enter(0);
        settle(&mut one);
        end(&mut one);
        assert_eq!(there(&one), [true; 3], "{n}");
    }
}

/// A table that programs share goes from all of them by a `TLBI` for each ASID, as what leads there goes for the ASID named alone, or by one for all.
#[test]
fn a_library_that_leaves_every_program_goes_from_all_once_each_is_told() {
    // Nothing is there then, a block, another table with the same entries, or the same one, which takes the right to run from its pages.
    for to in [
        0,
        MEMORY | GLOBAL & !2,
        (TABLES_AT + 41 * PAGE) | 3,
        (TABLES_AT + 40 * PAGE) | 3 | 1 << 60,
    ] {
        for len in [1 << 25, 4 << 25, PAGE] {
            // Before the others are back, one of them may find what is there now.
            for (finds, each) in [(false, false), (false, true), (true, false), (true, true)] {
                let (machine, shape) = machine(true, 80);
                let library = TABLES_AT + 40 * PAGE;
                for table in [library, library + PAGE] {
                    machine.world().tables.insert(table, MEMORY | GLOBAL);
                }
                let mut one = One::new(&machine, shape);
                let spaces = [0, 1, 3];
                for space in spaces {
                    let link = link_of(&machine, space);
                    machine.world().tables.insert(link, library | 3);
                }
                for round in 0..9 {
                    one.enter(spaces[round % 3]);
                    one.touch(COMMON);
                    one.invalidate(Some(ENDED), COMMON, 1 << 25);
                    one.settle();
                }
                for space in spaces {
                    one.enter(space);
                    one.touch(COMMON);
                }
                for space in spaces {
                    let link = link_of(&machine, space);
                    machine.world().tables.insert(link, to);
                }
                one.tell(each, COMMON, len);
                let case = format!("{to:#x}, {len:#x}, {finds}, {each}");
                assert_eq!(one.reach(COMMON), None, "{case}");
                if finds && to != 0 {
                    one.touch(COMMON);
                }
                for space in [0, 1] {
                    one.enter(space);
                    assert_eq!(one.reach(COMMON), None, "{case}: {space}");
                }
            }
        }
    }
}

/// Nobody owes a `TLBI` for what is written to a table that nothing leads to. If it is back in its old place before a space that had pages of
/// it is used again, the way there is the one that the space knew.
#[test]
fn a_library_that_was_away_and_came_back_as_another_goes_from_all() {
    for (sleeps, finds, each, quarter) in
        (0..32).map(|n| (n & 1 != 0, n & 2 != 0, n & 4 != 0, n / 8 * 512))
    {
        let (machine, shape) = machine_of(1, true, 80, 2);
        let library = TABLES_AT + 40 * PAGE;
        let pages = [0, 1].map(|n| COMMON + (quarter + n) * PAGE);
        let ats = [0, 1].map(|n| library + (quarter + n) * 8);
        for (n, at) in (0..).zip(ats) {
            let entry = (MEMORY + n * PAGE) | GLOBAL;
            machine.world().tables.insert(at, entry);
        }
        let mut one = One::new(&machine, shape);
        let on = On { cpu: 1, ..one.on };
        let mut other = Shadow::new(&on, shape, 1, Some(RESERVED));
        let spaces = [0, 1, 3];
        for space in spaces {
            let link = link_of(&machine, space);
            machine.world().tables.insert(link, library | 3);
        }
        for round in 0..9 {
            one.enter(spaces[round % 3]);
            pages.iter().for_each(|&va| one.touch(va));
            one.invalidate(Some(ENDED), COMMON, 1 << 25);
            one.settle();
        }
        for space in spaces {
            one.enter(space);
            pages.iter().for_each(|&va| one.touch(va));
        }
        for space in spaces {
            let link = link_of(&machine, space);
            machine.world().tables.insert(link, 0);
        }
        let case = format!("{sleeps}, {finds}, {each}, {quarter}");
        if sleeps {
            one.shadow.sleep(&one.on);
            // A store leaves its CPU's buffer in time, but here only if told to, and the other vCPU waits until it sees this one asleep.
            Hardware::fence(&one.on);
            for op in to_all(&machine, each, COMMON, 1 << 25) {
                other.invalidate(&on, op);
            }
            other.finish(&on, 0);
        } else {
            one.tell(each, COMMON, 1 << 25);
            assert_eq!(pages.map(|va| one.reach(va)), [None; 2], "{case}");
        }
        one.write_at(None, ats[0], (MEMORY + 5 * PAGE) | GLOBAL);
        for space in spaces {
            let link = link_of(&machine, space);
            machine.world().tables.insert(link, library | 3);
        }
        if sleeps {
            one.shadow.wake(&one.on);
            assert_eq!(one.reach(pages[0]), None, "{case}");
        }
        if finds {
            one.touch(pages[0]);
            assert_eq!(one.reach(pages[0]), Some(MEMORY + 5 * PAGE), "{case}");
        }
        for space in [0, 1] {
            one.enter(space);
            let left = pages.map(|va| one.reach(va));
            assert_eq!(left, [None; 2], "{case}: {space}");
            one.touch(pages[0]);
            assert_eq!(one.reach(pages[0]), Some(MEMORY + 5 * PAGE), "{case}");
        }
    }
}

/// One program may do less with a library than another by its own entry above the table. If the other comes to that, it is told by its ASID.
#[test]
fn a_library_goes_where_it_loses_a_right_that_another_program_never_had() {
    const NEVER_RUN: u64 = 1 << 60;
    let (machine, shape) = machine(true, 80);
    let library = TABLES_AT + 40 * PAGE;
    machine.world().tables.insert(library, MEMORY | GLOBAL);
    let mut one = One::new(&machine, shape);
    for (space, rights) in [(0, 0), (1, NEVER_RUN)] {
        let link = link_of(&machine, space);
        machine.world().tables.insert(link, library | 3 | rights);
    }
    for round in 1..9 {
        one.enter(round % 2);
        one.touch(COMMON);
        one.settle();
    }
    one.enter(0);
    one.touch(COMMON);
    let link = link_of(&machine, 0);
    machine.world().tables.insert(link, library | 3 | NEVER_RUN);
    let asid = machine.world().guest.spaces[0].key.asid;
    one.invalidate(Some(asid), COMMON, 1 << 25);
    assert_eq!(one.reach(COMMON), None);
}

/// Of two pages that were written together, one is named by a `TLBI` first and then the other: neither stays.
#[test]
fn what_a_tlbi_for_one_asid_did_not_name_goes_with_the_next_one() {
    for apart in [1, 511, 512, 1500] {
        let (machine, shape) = machine(true, 80);
        let library = TABLES_AT + 40 * PAGE;
        let pages = [0, apart].map(|n| COMMON + n * PAGE);
        let ats = [0, apart].map(|n| library + n * 8);
        for (n, at) in (0..).zip(ats) {
            let entry = (MEMORY + n * PAGE) | GLOBAL;
            machine.world().tables.insert(at, entry);
        }
        let mut one = One::new(&machine, shape);
        for space in [0, 1] {
            let link = link_of(&machine, space);
            machine.world().tables.insert(link, library | 3);
        }
        for round in 0..6 {
            one.enter(round % 2);
            pages.iter().for_each(|&va| one.touch(va));
            one.invalidate(Some(ENDED), COMMON, 1 << 25);
            one.settle();
        }
        for space in [0, 1] {
            one.enter(space);
            pages.iter().for_each(|&va| one.touch(va));
        }
        for at in ats {
            one.write_at(None, at, 0);
        }
        // One beside them, which nobody has: the CPU sees that it was written, and keeps the table again as it changes spaces.
        one.invalidate(Some(ENDED), COMMON + 2 * PAGE, PAGE);
        one.enter(0);
        for va in pages {
            one.invalidate(Some(ENDED), va, PAGE);
        }
        for space in [1, 0] {
            one.enter(space);
            let left = pages.map(|va| one.reach(va).is_some());
            assert_eq!(left, [false; 2], "{apart} pages apart, {space}");
        }
    }
}

/// A fault brings the pages beside its own as well, whatever their size. A `TLBI` for another space that names one of these alone is found by the space
/// that was away.
#[test]
fn a_global_page_that_came_beside_another_goes_too_while_its_space_is_away() {
    for bits in [12, 14, 16] {
        for beside in 1..4 {
            let (machine, shape) = machine(true, 60);
            let low = 1 << 29;
            let links = [0, 1].map(|space| space_with_pages_of(&machine, space, low, bits));
            let table = TABLES_AT + 0xa_0000;
            let mut one = One::new(&machine, shape);
            for n in 0..4 {
                let entry = (MEMORY + (n << bits)) | GLOBAL;
                machine.world().tables.insert(table + n * 8, entry);
            }
            for link in links {
                one.write_at(None, link, table | 3);
            }
            one.enter(0);
            one.touch(low);
            let va = low + (beside << bits);
            assert!(one.reach(va).is_some(), "{bits} bits: it comes beside");
            one.enter(1);
            one.write_at(None, table + beside * 8, 0);
            one.invalidate(Some(ENDED), va, 1 << bits);
            one.enter(0);
            assert_eq!(one.reach(va), None, "{bits} bits, {beside}");
            assert!(one.reach(low).is_some(), "{bits} bits: nobody named it");
        }
    }
}

/// Whichever parts of a table are written while a space is away, by one `TLBI` or by several: what went from there is gone as it is
/// back, and nothing else is.
#[test]
fn a_space_looks_at_each_part_that_was_written_while_it_was_away() {
    // One in each 4 KiB of the table.
    let numbers = [3, 600, 1100, 1700];
    let pages = numbers.map(|n| COMMON + n * PAGE);
    for written in 1..16_u32 {
        for at_once in [true, false] {
            let (machine, shape) = machine(true, 80);
            let library = TABLES_AT + 40 * PAGE;
            for n in numbers {
                let entry = (MEMORY + n * PAGE) | GLOBAL;
                machine.world().tables.insert(library + n * 8, entry);
            }
            let mut one = One::new(&machine, shape);
            for space in [0, 1] {
                let link = link_of(&machine, space);
                machine.world().tables.insert(link, library | 3);
            }
            for round in 0..6 {
                one.enter(round % 2);
                pages.iter().for_each(|&va| one.touch(va));
                one.invalidate(Some(ENDED), COMMON, 1 << 25);
                one.settle();
            }
            one.enter(1);
            pages.iter().for_each(|&va| one.touch(va));
            one.enter(0);
            let is_written = |n: usize| written >> n & 1 != 0;
            for n in (0..4).filter(|&n| is_written(n)) {
                one.write_at(None, library + numbers[n] * 8, 0);
                if !at_once {
                    one.invalidate(Some(ENDED), COMMON, 1 << 25);
                }
            }
            one.invalidate(Some(ENDED), COMMON, 1 << 25);
            one.enter(1);
            let left = pages.map(|va| one.reach(va).is_some());
            let expected = [0, 1, 2, 3].map(|n| !is_written(n));
            assert_eq!(left, expected, "{written:#b}, at once: {at_once}");
        }
    }
}

/// The kernel puts another page in a library's place, and one program finds it before the `TLBI`: another still has the old one.
#[test]
fn a_space_with_an_older_page_than_another_has_loses_it() {
    for way in ways() {
        for newer in [0, 1] {
            let (machine, shape) = machine(true, 80);
            let library = TABLES_AT + 40 * PAGE;
            machine.world().tables.insert(library, MEMORY | GLOBAL);
            let mut one = One::new(&machine, shape);
            for space in [0, 1] {
                let link = link_of(&machine, space);
                machine.world().tables.insert(link, library | 3);
            }
            for round in 0..6 {
                one.enter(round % 2);
                one.touch(COMMON);
                one.settle();
            }
            one.enter(newer);
            let own = machine.world().guest.spaces[newer].key.asid;
            one.invalidate(Some(own), COMMON, PAGE);
            one.write_at(way, library, (MEMORY + PAGE) | GLOBAL);
            one.touch(COMMON);
            one.invalidate(Some(ENDED), COMMON, 1 << 25);
            for space in [1 - newer, newer] {
                one.enter(space);
                let page = one.reach(COMMON);
                let is_right = page.is_none_or(|pa| pa == MEMORY + PAGE);
                assert!(
                    is_right,
                    "{way:?}, {newer} has the newer one, {space}: {page:x?}"
                );
            }
        }
    }
}

/// Nobody does a `TLBI` for this CPU alone, so it has to keep the tables that others would have use for as programs change.
#[test]
fn libraries_come_to_stay_as_programs_change() {
    let (machine, shape) = machine(true, 80);
    let library = TABLES_AT + 40 * PAGE;
    machine.world().tables.insert(library, MEMORY | GLOBAL);
    let mut one = One::new(&machine, shape);
    for space in [0, 1] {
        let link = link_of(&machine, space);
        machine.world().tables.insert(link, library | 3);
    }
    let (mut gone, mut looks) = (0, 0);
    for round in 0..300 {
        machine.world().steps = 0;
        one.enter(round % 2);
        if one.reach(COMMON).is_none() {
            gone += 1;
            one.touch(COMMON);
        }
        // It is written now and then, to what it was.
        if round % 100 == 99 {
            one.write_at(Some(WINDOWS[0]), library, MEMORY | GLOBAL);
        }
        let before = machine.world().reads;
        one.invalidate(Some(ENDED), COMMON, 1 << 25);
        looks += usize::from(machine.world().reads != before);
        let is_kept = machine.world().keepers(library) == 1;
        assert!(is_kept || round % 100 < 20 || round % 100 == 99, "{round}");
    }
    assert_eq!(gone, 2, "once for each space");
    // While everyone keeps it, and nobody has written to it, the entries are not looked at.
    assert!((3..120).contains(&looks), "{looks} times of 300");
}

/// A block is for many times what a table is for, and a `TLBI` may name any address in it.
#[test]
fn a_global_block_goes_by_any_of_its_addresses() {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    let first = COMMON & !((1 << 30) - 1) | 1 << 30;
    // A run of 32 blocks of 32 MiB, whose entries say that they are one: 1 GiB.
    let set = |machine: &Machine, pa: u64| {
        for space in [0, 1] {
            let above = machine.world().guest.table_above(space, NEAR);
            for n in 0..32 {
                let entry = (pa + (n << 25)) | (GLOBAL & !2) | 1 << 52;
                let at = above + ((first >> 25) + n) * 8;
                machine.world().tables.insert(at, entry);
            }
        }
    };
    for (n, named) in (0..).zip([0, 1, 3, 31]) {
        // The place was a table's before, or another block's.
        set(&machine, (4 + n) << 30);
        for space in [0, 1] {
            one.enter(space);
            one.touch(first);
        }
        set(&machine, (12 + n) << 30);
        one.invalidate(Some(ENDED), first + (named << 25) + 5 * PAGE, PAGE);
        assert_eq!(one.reach(first), None, "{named}");
        one.enter(0);
        assert_eq!(one.reach(first), None, "{named}");
    }
}

/// Libraries at two addresses so far apart that a vCPU has one number for both.
#[test]
fn a_library_far_from_another_goes_with_a_tlbi_for_one_asid_too() {
    const FAR: u64 = COMMON + (1 << 37);
    let (machine, shape) = machine(true, 80);
    let [near, far, middle] = [40, 41, 42].map(|n| TABLES_AT + n * PAGE);
    let mut one = One::new(&machine, shape);
    for (table, pa) in [(near, MEMORY), (far, MEMORY + PAGE)] {
        machine.world().tables.insert(table, pa | GLOBAL);
    }
    let link = link_of(&machine, 0);
    let first = machine.world().guest.spaces[0].key.table;
    let add = |at, table| machine.world().tables.insert(at, table | 3);
    add(link, near);
    add(first + 2 * 8, middle);
    add(middle + (COMMON >> 25) * 8, far);
    for round in 0..4 {
        one.enter(0);
        one.touch(COMMON);
        one.touch(FAR);
        one.enter(1);
        machine
            .world()
            .tables
            .insert(far, (MEMORY + (round + 2) * PAGE) | GLOBAL);
        one.invalidate(Some(ENDED), FAR, 1 << 25);
        one.enter(0);
        assert_eq!(one.reach(FAR), None, "{round}");
    }
}

#[test]
fn libraries_change_while_programs_come_and_go() {
    const TABLES: usize = 12;
    const PLACES: [u64; 4] = [0, 1, 5, 700];
    let asids = [1, 2, 0, 3];
    for (seed, frames) in [(1, 24), (2, 30), (3, 40), (4, 90), (5, 90)] {
        let (machine, shape) = machine(seed % 2 == 0, frames);
        let mut one = One::new(&machine, shape);
        one.touch_kernel();
        let table = |n: usize| TABLES_AT + (40 + n as u64) * PAGE;
        let mut random = Random(seed);
        let mut pages = [[None; PLACES.len()]; TABLES];
        let mut has: [[Option<usize>; 4]; 4] = [[None; 4]; 4];
        let (mut brought, mut told) = (0, 0);
        for round in 0..6000 {
            // Each round is a run of its own, as far as it matters how long one takes.
            machine.world().steps = 0;
            let space = [0, 1, 3][random.below(3)];
            if random.one_in(20) {
                // Mostly all have the same table there.
                let place = random.below(4);
                let to = if random.one_in(3) {
                    random.below(TABLES)
                } else {
                    place
                };
                has[space][place] = Some(to);
                let link = link_of(&machine, space) + place as u64 * 8;
                machine.world().tables.insert(link, table(to) | 3);
                let va = COMMON + ((place as u64) << 25);
                one.invalidate(Some(asids[space]), va, 1 << 25);
            }
            // An entry leads elsewhere or nowhere. Who tells of it does so for an ASID that nobody has.
            let (n, at) = (random.below(TABLES), random.below(PLACES.len()));
            if random.one_in(4) {
                let to = MEMORY + random.below(1 << 14) as u64 * PAGE;
                pages[n][at] = (!random.one_in(3)).then_some(to);
                let entry = pages[n][at].map_or(0, |pa| pa | GLOBAL);
                let way = [Some(WINDOWS[0]), Some(WINDOWS[1]), None][random.below(3)];
                one.write_at(way, table(n) + PLACES[at] * 8, entry);
                for place in 0..4 {
                    if has.iter().any(|has| has[place] == Some(n)) {
                        let near = COMMON + ((place as u64) << 25);
                        let (va, len) = match random.below(4) {
                            0 => (COMMON, 4 << 25),
                            1 => (near, 1 << 25),
                            // From the middle of it on, or up to there.
                            2 if at < 3 => (near, 6 * PAGE),
                            2 => (near + 6 * PAGE, 3 << 25),
                            _ => (near + PLACES[at] * PAGE, PAGE),
                        };
                        one.invalidate(Some(ENDED), va, len);
                        told += 1;
                    }
                }
            } else if random.one_in(2) {
                one.invalidate(Some(ENDED), COMMON, 4 << 25);
            }
            if random.one_in(3) {
                one.invalidate_here(Op::All);
            }
            for next in [space, one.space] {
                for (place, n) in (0..).zip(has[one.space]) {
                    for (at, page) in PLACES.into_iter().enumerate() {
                        let va = COMMON + (place << 25) + page * PAGE;
                        let right = n.and_then(|n| pages[n][at]);
                        let there = one.reach(va);
                        assert!(there.is_none() || there == right, "{seed}: round {round}");
                        brought += usize::from(there.is_some());
                        if right.is_some() && random.one_in(3) {
                            one.touch(va);
                        }
                    }
                }
                let kernel = one.reach(KERNEL);
                assert!(kernel.is_none_or(|pa| pa == MEMORY + 40 * PAGE));
                one.enter(next);
            }
        }
        assert!(brought > 5000 && told > 500, "{brought} {told}");
    }
}

/// An address goes by one table, by another one for a while, and by the first again, in which nobody has written meanwhile. What came by the other one is
/// no word of the first.
fn by_another_table_for_a_while(va: u64, rest: u64) {
    let (machine, shape) = machine(true, 60);
    let mut one = One::new(&machine, shape);
    let link = machine.world().guest.table_above(0, va) + (va >> 25 & 0x7ff) * 8;
    let first = machine.world().guest.entry_of(0, va) & !(PAGE - 1);
    let place = va >> 14 & 0x7ff;
    let other = MEMORY + 50 * PAGE;
    {
        let mut w = machine.world();
        w.tables.insert(first + place * 8, MEMORY | rest);
        w.tables.insert(SPARE_TABLE + place * 8, other | rest);
    }
    let whole = Op::Range {
        asid: None,
        va: va & !((1 << 25) - 1),
        len: 1 << 25,
    };
    // Both tables are kept.
    for table in [SPARE_TABLE, first] {
        one.write_at(None, link, table | 3);
        one.look();
        one.touch(va);
        one.settle();
    }
    assert_eq!(one.reach(va), Some(MEMORY));
    one.write_at(None, link, SPARE_TABLE | 3);
    // The first one finds that all has changed, and the second one that all is right, as nothing is left.
    one.invalidate_here(whole);
    assert_eq!(one.reach(va), None);
    one.invalidate_here(whole);
    one.touch(va);
    assert_eq!(one.reach(va), Some(other));
    one.write_at(None, link, first | 3);
    one.look();
    assert_ne!(one.reach(va), Some(other), "{va:#x}");
}

#[test]
fn a_kernels_table_that_comes_back_does_not_bring_what_another_said() {
    by_another_table_for_a_while(KERNEL, OPEN);
}

#[test]
fn a_programs_table_that_comes_back_does_not_bring_what_another_said() {
    by_another_table_for_a_while(NEAR, OPEN | NOT_GLOBAL);
}

/// Pages of a program's by a table that is written before each of some looks, so that the vCPU has a copy of it.
fn with_a_copy(machine: &Machine, shape: Shape, way: Option<u64>) -> One<'_> {
    let mut one = One::new(machine, shape);
    one.have_a_copy(way);
    one
}

impl One<'_> {
    fn have_a_copy(&mut self, way: Option<u64>) {
        for n in 0..8 {
            self.set(NEAR + n * PAGE, (MEMORY + n * PAGE) | OPEN | NOT_GLOBAL);
            self.touch(NEAR + n * PAGE);
        }
        for n in 0..6 {
            self.write(way, NEAR + (100 + n) * PAGE, MEMORY | OPEN | NOT_GLOBAL);
            self.look();
        }
    }

    /// The table has each of the pages elsewhere for a while, and each time that is found.
    fn move_and_look(&mut self, way: Option<u64>) {
        for changed in 0..8 {
            let va = NEAR + changed * PAGE;
            let old = MEMORY + changed * PAGE;
            for to in [MEMORY + 50 * PAGE, old] {
                let before = self.reach(va);
                assert!(before.is_some_and(|before| before != to));
                self.write(way, va, to | OPEN | NOT_GLOBAL);
                self.look();
                assert_eq!(self.reach(va), None, "{way:x?}, {changed}");
                self.touch(va);
                self.write(way, NEAR + 100 * PAGE, 0);
                self.look();
                assert_eq!(self.reach(va), Some(to), "{way:x?}, {changed}");
            }
            for n in 0..8 {
                assert_eq!(self.reach(NEAR + n * PAGE), Some(MEMORY + n * PAGE));
            }
        }
    }
}

/// A program's table is compared with what it said last. That speaks for what was mapped then, and not for what came since.
#[test]
fn a_table_that_is_written_each_time_is_compared_all_the_same() {
    for way in ways() {
        let (machine, shape) = machine(true, 60);
        with_a_copy(&machine, shape, way).move_and_look(way);
    }
}

/// Two programs have tables for the same addresses.
#[test]
fn what_a_table_said_last_is_no_word_for_another_program() {
    let (machine, shape) = machine(true, 60);
    let mut one = with_a_copy(&machine, shape, None);
    one.enter(1);
    one.have_a_copy(None);
    for space in [0, 1, 0] {
        one.enter(space);
        one.move_and_look(None);
    }
}

/// The same words in another table mean something else where the table above that says that nobody may write.
#[test]
fn what_a_table_said_last_is_no_word_for_another_table() {
    const READ_ONLY: u64 = 1 << 62;
    let (machine, shape) = machine(true, 60);
    let mut one = with_a_copy(&machine, shape, None);
    let link = machine.world().guest.table_above(0, NEAR) + (NEAR >> 25) * 8;
    let writes = || {
        let mut w = machine.world();
        w.translate(0, NEAR, true, false, true).is_some()
    };
    assert!(writes());
    let mut w = machine.world();
    let first = NEAR >> 14 & 0x7ff;
    let table = w.guest.entry_of(0, NEAR) - first * 8;
    for at in (0..PAGE).step_by(8) {
        if let Some(&word) = w.tables.get(&(table + at)) {
            w.tables.insert(SPARE_TABLE + at, word);
        }
    }
    w.tables.insert(link, SPARE_TABLE | 3 | READ_ONLY);
    drop(w);
    one.look();
    assert!(!writes());
    one.touch(NEAR);
    assert!(!writes());
}

/// Two tables take turns behind one entry. That nobody has written the one since says nothing of the other, though both may have been
/// written as often as each other by the time of the next look.
#[test]
fn that_a_table_was_not_written_is_no_word_for_the_one_that_comes_after_it() {
    for (way, writes) in ways().flat_map(|way| (0..5).map(move |writes| (way, writes))) {
        let (machine, shape) = machine(true, 60);
        let mut one = One::new(&machine, shape);
        let link = machine.world().guest.table_above(0, NEAR) + (NEAR >> 25) * 8;
        let tables = [machine.world().guest.entry_of(0, NEAR), SPARE_TABLE];
        assert_eq!(tables[0] % PAGE, 0);
        for (table, n) in tables.into_iter().zip([0, 5]) {
            one.write_at(None, link, table | 3);
            one.write_at(way, table, (MEMORY + n * PAGE) | OPEN);
            one.look();
            one.touch(NEAR);
            one.settle();
        }
        for _ in 0..writes {
            one.write_at(way, tables[0] + 64, 0);
            one.settle();
        }
        one.write_at(None, link, tables[0] | 3);
        one.look();
        one.touch(NEAR);
        one.settle();
        one.write_at(None, link, tables[1] | 3);
        one.look();
        one.touch(NEAR);
        one.write_at(way, tables[1], 0);
        one.look();
        assert_eq!(one.reach(NEAR), None, "{way:x?}, {writes}");
    }
}

/// A fault brings the pages beside it too. What a vCPU knows of their entries from before it is no word for those: here the page was read-only then,
/// may be written as the fault beside it comes, and is read-only again behind it.
#[test]
fn a_page_that_came_beside_another_goes_by_what_is_said_now() {
    const READ_ONLY: u64 = 1 << 7;
    for way in ways() {
        let (machine, shape) = machine(true, 60);
        let mut one = with_a_copy(&machine, shape, way);
        let (touched, beside) = (NEAR + 12 * PAGE, NEAR + 13 * PAGE);
        let says = (MEMORY + 13 * PAGE) | OPEN | NOT_GLOBAL;
        let writes = || {
            let mut w = machine.world();
            w.translate(0, beside, true, false, true).is_some()
        };
        // One in the same line of ARM's table, so that the copy has the whole line.
        one.write(
            way,
            NEAR + 8 * PAGE,
            (MEMORY + 8 * PAGE) | OPEN | NOT_GLOBAL,
        );
        one.touch(NEAR + 8 * PAGE);
        one.write(way, touched, (MEMORY + 12 * PAGE) | OPEN | NOT_GLOBAL);
        one.write(way, beside, says | READ_ONLY);
        one.look();
        one.write(way, beside, says);
        one.touch(touched);
        assert!(writes(), "{way:x?}: it comes with the page beside it");
        one.write(way, beside, says | READ_ONLY);
        one.look();
        assert!(!writes(), "{way:x?}");
    }
}

/// A `TLBI` of one page is no look at those beside it. That one of them is another page now is for the next `TLBI` that names it.
#[test]
fn a_page_beside_that_of_a_tlbi_is_found_by_the_next_one_of_all() {
    let page = |n: u64| (MEMORY + n * PAGE) | OPEN | NOT_GLOBAL;
    for way in ways() {
        let (machine, shape) = machine(true, 60);
        let mut one = with_a_copy(&machine, shape, way);
        for n in [0, 4] {
            one.write(way, NEAR + n * PAGE, page(50 + n));
        }
        one.invalidate_here(Op::Range {
            asid: None,
            va: NEAR + 4 * PAGE,
            len: PAGE,
        });
        assert_eq!(one.reach(NEAR + 4 * PAGE), None, "{way:x?}");
        one.look();
        assert_eq!(one.reach(NEAR), None, "{way:x?}");
    }
}

/// A vCPU's `TLBI`s for itself alone, at random, while two programs and the kernel change their pages and whole tables. What is mapped is always
/// something that was there since the last one that named it. The programs have pages of 4, 16 or 64 KiB, and the kernel's are of 16.
/// Nobody may write behind some of the entries that lead to a table. Now and then the registers say something else: that such rights
/// don't count, that the top byte of an address does, or another ASID.
#[test]
fn a_tlbi_for_one_cpu_leaves_nothing_that_was_there_before_the_last() {
    const READ_ONLY: u64 = 1 << 7;
    // Each has three tables that take turns: two programs share theirs, and the last ones are the kernel's.
    const TABLES: usize = 3;
    // Of these lines of ARM's table, the first two are for the same 2 MiB, and with 16 KiB the next two as well.
    const PAGES: [u64; 12] = [0, 1, 2, 3, 5, 8, 9, 130, 131, 136, 300, 500];
    // The last ones lie in other 4 KiB of the table, where it has more than those.
    const LARGER: [u64; 12] = [0, 1, 2, 3, 5, 8, 9, 130, 131, 136, 600, 1500];
    let kernel = KERNEL + (5 << 25);
    // A program's has 64 KiB for itself, whatever its size.
    let table = |n: usize| match n as u64 {
        n @ 0..3 => TABLES_AT + 0xa_0000 + n * 0x1_0000,
        n => TABLES_AT + 0xd_0000 + (n - 3) * PAGE,
    };
    // Fewer than of the other runs, as each is a long one.
    let (first, count) = crate::tests::seeds();
    for seed in first..first + count.div_ceil(80) {
        let (machine, shape) = machine(seed % 2 == 0, 60);
        let mut one = One::new(&machine, shape);
        one.touch_kernel();
        let of_kernel = machine.world().guest.table_above(0, KERNEL);
        let bits = [12, 14, 16][seed as usize % 3];
        // Where a table of the last level begins with each of the sizes.
        let low = 1 << 29;
        let links = [
            space_with_pages_of(&machine, 0, low, bits),
            space_with_pages_of(&machine, 1, low, bits),
            of_kernel + (kernel >> 25 & 0x7ff) * 8,
        ];
        one.enter(0);
        let regions = [low, low, kernel];
        let sizes = [1 << bits, 1 << bits, PAGE];
        let pages = [bits, bits, 14].map(|bits| if bits == 12 { PAGES } else { LARGER });
        let mut random = Random(seed);
        let mut words = [[0; PAGES.len()]; 2 * TABLES];
        let mut has = [0, 1, TABLES];
        let mut is_shut = [false; 3];
        // Whether that doesn't count in the low and in the high half.
        let mut is_flat = [false; 2];
        let as_read = |word, who: usize, (is_shut, is_flat): ([bool; 3], [bool; 2])| {
            if is_shut[who] && !is_flat[who / 2] && word != 0 {
                word | READ_ONLY
            } else {
                word
            }
        };
        // All that an entry has been since the last `TLBI` for it.
        let mut were: [[Vec<u64>; PAGES.len()]; 3] = Default::default();
        for (link, n) in links.into_iter().zip(has) {
            one.write_at(None, link, table(n) | 3);
        }
        let (mut mapped, mut gone) = (0, 0);
        for round in 0..12_000 {
            machine.world().steps = 0;
            let way = [Some(WINDOWS[0]), Some(WINDOWS[1]), None][random.below(3)];
            // Whose, and which page.
            let (who, at) = (random.below(3), random.below(PAGES.len()));
            if random.one_in(150) {
                let (high, what) = (random.below(2), random.below(3));
                for space in &mut machine.world().guest.spaces[..2] {
                    let halves = [&mut space.regime.low, &mut space.regime.high];
                    let half = halves.into_iter().nth(high).unwrap().as_mut().unwrap();
                    match what {
                        0 => half.flat_permissions ^= true,
                        1 => half.tagged ^= true,
                        _ => {
                            space.key.asid ^= 0x40;
                            space.regime.asid = space.key.asid;
                        }
                    }
                }
                if what < 2 {
                    // As the monitor does it for a change of TCR.
                    one.shadow.drop_all(&one.on);
                    is_flat[high] ^= what == 0;
                    for (who, were) in were.iter_mut().enumerate() {
                        for (were, word) in were.iter_mut().zip(words[has[who]]) {
                            *were = vec![as_read(word, who, (is_shut, is_flat))];
                        }
                    }
                }
                one.enter(one.space);
            }
            match random.below(12) {
                0 => {
                    let n = has[who] / TABLES * TABLES + random.below(TABLES);
                    has[who] = n;
                    is_shut[who] = random.one_in(3);
                    let shut = u64::from(is_shut[who]) << 62;
                    one.write_at(way, links[who], table(n) | 3 | shut);
                    for (were, word) in were[who].iter_mut().zip(words[n]) {
                        were.push(as_read(word, who, (is_shut, is_flat)));
                    }
                }
                // For a while only whole tables change places, so that all of them come to be kept.
                1..5 if round / 500 % 3 != 2 => {
                    let n = has[who];
                    let page = MEMORY + (100 * n + 4 * at + random.below(2)) as u64 * sizes[who];
                    let kind = if who == 2 { OPEN } else { OPEN | NOT_GLOBAL };
                    let rights = random.pick(&[0, 0, READ_ONLY]);
                    let word = if random.one_in(5) {
                        0
                    } else {
                        page | kind | rights
                    };
                    words[n][at] = word;
                    one.write_at(way, table(n) + pages[who][at] * 8, word);
                    for who in (0..3).filter(|&who| has[who] == n) {
                        were[who][at].push(as_read(word, who, (is_shut, is_flat)));
                    }
                }
                5 => one.enter(1 - one.space),
                6..9 => {
                    let (from, count) =
                        random.pick(&[(0, 2048), (pages[who][at], 1), (0, 128), (4, 200)]);
                    let is_all = random.one_in(4);
                    if is_all && random.one_in(10) {
                        // Until all is kept that nobody writes to.
                        one.settle();
                    } else if is_all {
                        one.invalidate_here(Op::All);
                    } else {
                        let va = regions[who] + from * sizes[who];
                        one.invalidate_here(Op::Range {
                            asid: None,
                            va,
                            len: count * sizes[who],
                        });
                    }
                    for (other, were) in were.iter_mut().enumerate() {
                        for (n, were) in were.iter_mut().enumerate() {
                            let is_there = (from..from + count).contains(&pages[other][n]);
                            if is_all || is_there && regions[other] == regions[who] {
                                let word = words[has[other]][n];
                                *were = vec![as_read(word, other, (is_shut, is_flat))];
                            }
                        }
                    }
                }
                _ => {
                    let who = if who == 2 { 2 } else { one.space };
                    if words[has[who]][at] != 0 {
                        one.touch(regions[who] + pages[who][at] * sizes[who]);
                    }
                }
            }
            for who in [one.space, 2] {
                for (n, page) in pages[who].into_iter().enumerate() {
                    let va = regions[who] + page * sizes[who];
                    for write in [false, true] {
                        let there = machine.world().translate(0, va, write, false, true);
                        let Some(pa) = there else {
                            gone += 1;
                            continue;
                        };
                        let pa = pa - MEMORY_MOVED;
                        let is_right = were[who][n].iter().any(|word| {
                            word & 0xffff_ffff_f000 == pa && !(write && word & READ_ONLY != 0)
                        });
                        assert!(
                            is_right,
                            "{seed}: round {round}, {who}, page {page}, {write}"
                        );
                        mapped += 1;
                    }
                }
            }
        }
        assert!(mapped > 5000 && gone > 5000, "{mapped} {gone}");
    }
}

/// Gives a program of the first two other tables, for pages of so many address bits. Where the entry is that leads to the table for `va`.
fn space_with_pages_of(machine: &Machine, space: usize, va: u64, bits: u32) -> u64 {
    // Of the program's 39 bits of addresses.
    let stride = bits - 3;
    let mut above = 39;
    let mut at = TABLES_AT + 0xd_c000 + space as u64 * 2 * PAGE;
    let mut w = machine.world();
    let Space { key, regime } = w.guest.spaces[space];
    let registers = Registers {
        sctlr: 1,
        tcr: 25
            | 17 << 16
            | [0, 2, 1][(bits - 12) as usize / 2] << 14
            | 1 << 30
            | 5 << 32
            | 1 << 36,
        ttbr0: at | u64::from(key.asid) << 48,
        ttbr1: regime.high.unwrap().table,
        mair: 0x04ff,
        pa_bits: regime.pa_bits,
        wide: false,
    };
    w.guest.spaces[space] = Space {
        key: Key { table: at, ..key },
        regime: Regime::new(&registers).unwrap(),
    };
    loop {
        // What one entry of this level is for.
        let entry = bits + (above - bits - 1) / stride * stride;
        let link = at + (va >> entry & ((1 << (above - entry)) - 1)) * 8;
        if entry == bits + stride {
            return link;
        }
        at += PAGE;
        w.tables.insert(link, at | 3);
        above = entry;
    }
}
