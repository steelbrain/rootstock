//! One vCPU unmaps a page, from its `TLBI` to the end of its `dsb`, between any two steps of what
//! another does with its tables. It must either have to wait for that one, or be right that the page
//! is out of use: no older store to it is still under way, and nothing leads to it afterwards.
//!
//! The random runs meet most of these moments and not all: some are two steps wide.
use crate::arm::{
    FAR, LONELY_TABLE, MEMORY_ENDS, MEMORY_MOVED, SPARE_TABLE, Space, TABLES_AT, WINDOWS,
};
use crate::steps::{KERNEL, MEMORY, NEAR, NOT_GLOBAL, OPEN, PAGE, PRIVATE, machine_of};
use crate::x86::{Machine, On, Pending, RESERVED};
use mmu::{Access, Filled, Hardware, Op, Shadow, Tables, walk};
use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

/// A CPU on which something happens before every step; `true`: the step is a turn of waiting.
struct Watched<'a> {
    on: On<'a>,
    before: &'a dyn Fn(bool),
}

impl Watched<'_> {
    fn step(&self) -> &On<'_> {
        (self.before)(false);
        &self.on
    }
}

impl Tables for Watched<'_> {
    fn read(&self, at: u64) -> Option<u64> {
        self.step().read(at)
    }
}

impl Hardware for Watched<'_> {
    fn load(&self, word: usize) -> u64 {
        self.step().load(word)
    }
    fn store(&self, word: usize, value: u64) {
        self.step().store(word, value);
    }
    fn clear(&self, word: usize, words: usize) {
        self.step().clear(word, words);
    }
    fn copy(&self, from: usize, to: usize, words: usize) {
        self.step().copy(from, to, words);
    }
    fn add(&self, word: usize, value: u64) -> u64 {
        self.step().add(word, value)
    }
    fn fence(&self) {
        self.step().fence();
    }
    fn frame(&self, word: usize) -> u64 {
        self.on.frame(word)
    }
    fn forget(&self, va: u64) {
        self.step().forget(va);
    }
    fn forget_space(&self) {
        self.step().forget_space();
    }
    fn forget_all(&self) {
        self.step().forget_all();
    }
    fn use_tables(&self, root: u64, tag: u16, keep: bool) {
        self.step().use_tables(root, tag, keep);
    }
    fn use_for_users(&self, top: Option<(u64, u16)>) {
        self.step().use_for_users(top);
    }
    fn request(&self, cpus: u64) {
        self.step().request(cpus);
    }
    fn pause(&self) {
        (self.before)(true);
    }
    fn is_held(&self, cpu: usize, _: u32) -> bool {
        self.on.machine.world().cpus[cpu].is_off()
    }
    fn guest_physical(&self, pa: u64) -> u64 {
        self.on.guest_physical(pa)
    }
    fn is_memory(&self, pa: u64) -> bool {
        self.on.is_memory(pa)
    }
    fn page(&self, at: u64) -> Option<usize> {
        self.on.page(at)
    }
    fn address(&self, page: usize) -> u64 {
        self.on.address(page)
    }
    fn is_plain(&self, pa: u64, len: u64) -> bool {
        self.on.is_plain(pa, len)
    }
}

/// The vCPU that is watched.
struct Vcpu<'a> {
    h: Watched<'a>,
    shadow: Shadow,
    /// The page has been unmapped and the `dsb` was over without a wait.
    gone: &'a Cell<bool>,
}

impl Vcpu<'_> {
    fn enter(&mut self, space: usize) {
        let Space { key, regime } = self.h.on.machine.world().guest.spaces[space];
        assert_eq!(self.shadow.enter(&self.h, &regime, key), Ok(()));
    }

    fn fill(&mut self, space: usize, va: u64) -> bool {
        self.fill_for(space, va, Access::Read)
    }

    fn fill_for(&mut self, space: usize, va: u64, access: Access) -> bool {
        let regime = self.h.on.machine.world().guest.spaces[space].regime;
        let filled = self.shadow.fill(&self.h, &regime, va, access, false, false);
        filled == Ok(Filled::Mapped)
    }

    /// A `TLBI` of all for itself, in the first space.
    fn look(&mut self) {
        let regime = self.h.on.machine.world().guest.spaces[0].regime;
        self.shadow.invalidate_here(&self.h, &regime, Op::All);
    }

    /// The same for some addresses.
    fn look_at(&mut self, va: u64, len: u64) {
        let regime = self.h.on.machine.world().guest.spaces[0].regime;
        let asid = None;
        let op = Op::Range { asid, va, len };
        self.shadow.invalidate_here(&self.h, &regime, op);
    }

    fn reach(&self, va: u64) -> Option<u64> {
        let pa = self
            .h
            .on
            .machine
            .world()
            .translate(self.h.on.cpu, va, false, false, true);
        pa.map(|pa| pa - MEMORY_MOVED)
    }
}

/// The other had to wait.
struct Waits;

/// Something that the ARM system never reads, for a store that is seen to go by.
const MARK: u64 = 8;

/// The kernel's window to all tables, a block of 32 MiB.
const TABLES: u64 = WINDOWS[0];

/// Where the entry for it is.
fn window_entry(machine: &Machine) -> u64 {
    machine.world().guest.table_above(0, KERNEL) + (TABLES >> 25 & 0x7ff) * 8
}

/// Does `before`, then `during` again and again, with the page at `va` of `space` unmapped by another
/// vCPU before another step each time. How often that had no need to wait, and how often it had.
fn at_every_point(
    of: (usize, u64),
    frames: usize,
    before: impl Fn(&mut Vcpu<'_>),
    during: impl Fn(&mut Vcpu<'_>),
) -> (usize, usize) {
    changed_at_every_point(of, 0, frames, before, during)
}

/// The same, where ARM's entry of the page becomes `to`, which leads to another one or to none.
fn changed_at_every_point(
    (space, va): (usize, u64),
    to: u64,
    frames: usize,
    before: impl Fn(&mut Vcpu<'_>),
    during: impl Fn(&mut Vcpu<'_>),
) -> (usize, usize) {
    let (mut free, mut waited) = (0, 0);
    // Whether TLB entries have tags, whether walks see waiting stores, and how many of those are out
    // when the other one looks.
    let ways = (0..12).map(|n| (n & 1 != 0, n & 2 != 0, [0, 1, usize::MAX][n / 4]));
    for (tags, forwards, out) in ways {
        for point in 0.. {
            let (machine, shape) = machine_of(1, tags, frames, 2);
            machine.world().forwards = forwards;
            let is_kernels = va == KERNEL || va == TABLES;
            let entry = if va == TABLES {
                window_entry(&machine)
            } else {
                let entry = machine.world().guest.entry_of(space, va);
                let global = if is_kernels { 0 } else { NOT_GLOBAL };
                machine.world().tables.insert(entry, MEMORY | OPEN | global);
                entry
            };
            let on = |cpu| On {
                machine: &machine,
                cpu,
            };
            let unmaps = Watched {
                on: on(0),
                before: &|waits| {
                    if waits {
                        resume_unwind(Box::new(Waits));
                    }
                },
            };
            let other = RefCell::new(Shadow::new(&unmaps, shape, 0, Some(RESERVED)));
            let (left, gone, fired) = (Cell::new(None), Cell::new(false), Cell::new(false));
            let watch = |_| {
                machine.world().load_translation(1, va);
                match left.get() {
                    Some(0) => left.set(None),
                    Some(n) => return left.set(Some(n - 1)),
                    None => return,
                }
                fired.set(true);
                machine.world().drain(1, out);
                machine.world().tables.insert(entry, to);
                let mut other = other.borrow_mut();
                let asid = (!is_kernels).then_some(machine.world().guest.spaces[space].key.asid);
                let done = catch_unwind(AssertUnwindSafe(|| {
                    let op = Op::Range {
                        asid,
                        va,
                        len: PAGE,
                    };
                    other.invalidate(&unmaps, op);
                    other.finish(&unmaps, 0);
                }));
                gone.set(done.is_ok());
                if done.is_ok() {
                    let w = machine.world();
                    let mut waiting = w.cpus[1].buffer.iter();
                    let old = waiting.any(|p| matches!(p, Pending::Table(MARK, _)));
                    assert!(!old, "an older store is still under way at step {point}");
                }
            };
            let h = Watched {
                on: on(1),
                before: &watch,
            };
            let mut v = Vcpu {
                shadow: Shadow::new(&h, shape, 1, Some(RESERVED)),
                h,
                gone: &gone,
            };
            before(&mut v);
            left.set(Some(point));
            during(&mut v);
            left.set(None);
            if !fired.get() {
                break;
            }
            if gone.get() {
                free += 1;
                let reached = v.reach(va);
                let how = format!("step {point}, tags {tags}, forwards {forwards}, {out} out");
                assert_ne!(reached, Some(MEMORY), "an unmapped page is in reach: {how}");
                assert!(to != 0 || reached.is_none(), "another page is there: {how}");
            } else {
                waited += 1;
            }
        }
    }
    (free, waited)
}

/// Uses the page at `va` of a space in which `v` is, with a store that takes its time.
fn hold(v: &mut Vcpu<'_>, space: usize, va: u64) {
    assert!(v.fill(space, va));
    assert_eq!(v.reach(va), Some(MEMORY));
    let on = v.h.on;
    on.machine.world().push(on.cpu, Pending::Table(MARK, 1));
}

fn map(machine: &Machine, space: usize, va: u64, value: u64) {
    let mut w = machine.world();
    let entry = w.guest.entry_of(space, va);
    w.tables.insert(entry, value);
}

#[test]
fn while_the_space_that_has_it_is_entered() {
    let counts = at_every_point(
        (0, NEAR),
        24,
        |v| {
            v.enter(0);
            hold(v, 0, NEAR);
            v.enter(1);
        },
        |v| v.enter(0),
    );
    assert!(counts.0 > 0 && counts.1 > 0, "{counts:?}");
}

#[test]
fn while_the_space_that_has_it_is_left() {
    for va in [NEAR, KERNEL, PRIVATE + 3 * PAGE] {
        let counts = at_every_point(
            (0, va),
            24,
            |v| {
                v.enter(0);
                hold(v, 0, va);
            },
            |v| v.enter(1),
        );
        assert!(counts.0 + counts.1 > 0, "{va:#x}: {counts:?}");
    }
}

#[test]
fn while_it_is_filled() {
    for va in [NEAR, FAR, KERNEL, PRIVATE + 3 * PAGE] {
        let counts = at_every_point(
            (0, va),
            24,
            |v| v.enter(0),
            |v| {
                v.fill(0, va);
            },
        );
        assert!(counts.0 > 0 && counts.1 > 0, "{va:#x}: {counts:?}");
    }
}

#[test]
fn while_it_is_filled_with_the_page_beside_it() {
    for va in [NEAR, KERNEL] {
        let beside = va + PAGE;
        let global = if va == KERNEL { 0 } else { NOT_GLOBAL };
        let another = MEMORY + 7 * PAGE;
        for to in [0, another | OPEN | global] {
            let counts = changed_at_every_point(
                (0, va),
                to,
                24,
                |v| {
                    v.enter(0);
                    map(v.h.on.machine, 0, beside, (MEMORY + PAGE) | OPEN | global);
                },
                |v| {
                    assert!(v.fill(0, beside));
                    // Nobody asked for it, but it is there for as long as ARM's tables have it.
                    let entry = v.h.on.machine.world().guest.entry_of(0, va);
                    let now = v.h.on.machine.world().tables[&entry];
                    let there = v.reach(va);
                    assert!(now == to || there == Some(MEMORY));
                    assert!(there != Some(another) || now == to);
                },
            );
            assert!(counts.0 > 0 && counts.1 > 0, "{va:#x}: {counts:?}");
        }
    }
}

#[test]
fn while_another_page_needs_its_room() {
    let counts = at_every_point(
        (0, NEAR),
        16,
        |v| {
            v.enter(0);
            for n in 0..11 {
                map(v.h.on.machine, 0, NEAR + (n + 1) * (2 << 20), MEMORY | OPEN);
                assert!(v.fill(0, NEAR + (n + 1) * (2 << 20)));
            }
            hold(v, 0, NEAR);
            map(v.h.on.machine, 0, FAR, MEMORY | OPEN);
        },
        |v| {
            v.fill(0, FAR);
        },
    );
    assert!(counts.0 > 0 && counts.1 > 0, "{counts:?}");
}

#[test]
fn while_one_that_has_it_wakes() {
    let counts = at_every_point(
        (0, NEAR),
        24,
        |v| {
            v.enter(0);
            hold(v, 0, NEAR);
            v.shadow.sleep(&v.h);
        },
        |v| v.shadow.wake(&v.h),
    );
    assert!(counts.0 > 0 && counts.1 > 0, "{counts:?}");
}

#[test]
fn while_it_is_read_by_hand() {
    // One that has it in its tables too is asked by an interrupt. If the host has taken its CPU away amid the access, it still ends that before it
    // takes the interrupt.
    for holds in [false, true] {
        let counts = at_every_point(
            (0, NEAR),
            24,
            |v| {
                v.enter(0);
                if holds {
                    hold(v, 0, NEAR);
                }
            },
            |v| {
                let regime = v.h.on.machine.world().guest.spaces[0].regime;
                let gone = v.gone;
                v.shadow.by_hand(&v.h, |h| {
                    h.on.goes_off(holds);
                    let was_gone = gone.get();
                    let found = walk(h, &regime, NEAR, false).is_ok();
                    // The access itself, and a moment before it.
                    h.is_memory(0);
                    (h.before)(false);
                    assert!(
                        !found || was_gone == gone.get(),
                        "a page went under an access"
                    );
                    h.on.goes_off(false);
                });
            },
        );
        // Whoever drops it always waits for one that has it.
        assert!(
            (counts.0 > 0 || holds) && counts.1 > 0,
            "{holds}: {counts:?}"
        );
    }
}

/// What makes a page a device's.
const DEVICES: u64 = OPEN | NOT_GLOBAL | 4;
const DEVICE: u64 = MEMORY | DEVICES;

/// Has ARM's tables call the page at `va` of the first space a device's, and the vCPU know that way.
fn know_device(v: &mut Vcpu<'_>, va: u64) {
    know_device_at(v, va, MEMORY);
}

/// The same for one at the physical address `pa`.
fn know_device_at(v: &mut Vcpu<'_>, va: u64, pa: u64) {
    v.enter(0);
    let entry = v.h.on.machine.world().guest.entry_of(0, va);
    v.h.on.machine.world().tables.insert(entry, pa | DEVICES);
    let regime = v.h.on.machine.world().guest.spaces[0].regime;
    let filled = v.shadow.fill(&v.h, &regime, va, Access::Read, false, false);
    assert!(matches!(filled, Ok(Filled::ByHand(_))), "{filled:?}");
    assert!(v.shadow.has_device(va));
}

/// A read of a device's page. `is_there` hears whether its way was still known, and whether the other's `dsb` has returned under it.
fn read_device(v: &mut Vcpu<'_>, va: u64, is_there: impl Fn(bool, bool)) {
    let regime = v.h.on.machine.world().guest.spaces[0].regime;
    let gone = v.gone;
    v.shadow.by_hand_with(&v.h, |shadow, h| {
        let before = gone.get();
        let asked = (false, false, false);
        let found = shadow.device(h, &regime, va, asked).is_some();
        h.is_memory(0);
        (h.before)(false);
        is_there(found, before != gone.get());
    });
}

#[test]
fn while_a_device_is_read_there() {
    let counts = at_every_point(
        (0, NEAR),
        24,
        |v| know_device(v, NEAR),
        |v| {
            read_device(v, NEAR, |found, went| {
                assert!(!found || !went, "a page went under an access");
            });
        },
    );
    assert!(counts.0 > 0 && counts.1 > 0, "{counts:?}");
}

/// The device may take seconds to answer.
#[test]
fn nobody_waits_for_a_device_whose_mapping_stays() {
    let nobody_waited = Cell::new(0);
    let counts = changed_at_every_point(
        (0, NEAR),
        DEVICE,
        24,
        |v| know_device(v, NEAR),
        |v| {
            read_device(v, NEAR, |found, went| {
                assert!(found);
                nobody_waited.set(nobody_waited.get() + usize::from(went));
            });
        },
    );
    // While it walks they do.
    assert!(counts.0 > 0 && counts.1 > 0, "{counts:?}");
    assert!(nobody_waited.get() > 0);
}

/// The way to the one is never taken for that to the other.
#[test]
fn while_a_device_is_read_there_behind_another() {
    let counts = at_every_point(
        (0, FAR),
        24,
        |v| {
            // Of those that are remembered in different places.
            know_device(v, NEAR + PAGE);
            know_device(v, FAR);
            read_device(v, NEAR + PAGE, |found, _| assert!(found));
        },
        |v| {
            read_device(v, FAR, |found, went| {
                assert!(!found || !went, "a page went under an access");
            });
        },
    );
    assert!(counts.0 > 0 && counts.1 > 0, "{counts:?}");
}

/// What a vCPU said of its last access is not taken for what it does now.
#[test]
fn while_it_is_read_by_hand_behind_a_device() {
    let counts = at_every_point(
        (0, FAR),
        24,
        |v| know_device(v, NEAR),
        |v| {
            read_device(v, NEAR, |found, _| assert!(found));
            let regime = v.h.on.machine.world().guest.spaces[0].regime;
            let gone = v.gone;
            v.shadow.by_hand(&v.h, |h| {
                let was_gone = gone.get();
                let found = walk(h, &regime, FAR, false).is_ok();
                h.is_memory(0);
                (h.before)(false);
                assert!(
                    !found || was_gone == gone.get(),
                    "a page went under an access"
                );
            });
        },
    );
    assert!(counts.0 > 0 && counts.1 > 0, "{counts:?}");
}

#[test]
fn nobody_waits_for_a_vcpu_that_sleeps() {
    let (free, waited) = at_every_point(
        (0, NEAR),
        24,
        |v| {
            v.enter(0);
            hold(v, 0, NEAR);
            v.shadow.sleep(&v.h);
            v.h.fence();
        },
        |v| {
            v.h.fence();
            v.shadow.wake(&v.h);
        },
    );
    // The first step of each of the twelve ways is before anything of `wake`.
    assert!(free >= 12 && waited > 0, "{free} {waited}");
}

#[test]
fn an_entry_of_the_log_is_not_read_while_it_is_written_over() {
    // The vCPU stops at some step of working through the log, for as long as another takes to go
    // round it once and to be stopped itself, at some step of writing over the entry in question.
    let mut finished = 0;
    for point in 0..12 {
        for writes in 0..10 {
            let (machine, shape) = machine_of(1, false, 24, 2);
            let on = |cpu| On {
                machine: &machine,
                cpu,
            };
            map(&machine, 0, NEAR, MEMORY | OPEN | NOT_GLOBAL);
            let (left_to_write, left) = (Cell::new(None), Cell::new(None));
            let writer = Watched {
                on: on(0),
                before: &|waits| match left_to_write.get() {
                    _ if waits => resume_unwind(Box::new(Waits)),
                    Some(0) => resume_unwind(Box::new(Waits)),
                    Some(n) => left_to_write.set(Some(n - 1)),
                    None => {}
                },
            };
            let other = RefCell::new(Shadow::new(&writer, shape, 0, Some(RESERVED)));
            let far = Op::Range {
                asid: Some(1),
                va: FAR,
                len: PAGE,
            };
            let watch = |waits| {
                if waits {
                    resume_unwind(Box::new(Waits));
                }
                match left.get() {
                    Some(0) => left.set(None),
                    Some(n) => return left.set(Some(n - 1)),
                    None => return,
                }
                let mut other = other.borrow_mut();
                for _ in 1..shape.log {
                    other.invalidate(&writer, far);
                }
                left_to_write.set(Some(writes));
                let _ = catch_unwind(AssertUnwindSafe(|| other.invalidate(&writer, far)));
                left_to_write.set(None);
                machine.world().drain(0, usize::MAX);
            };
            let h = Watched {
                on: on(1),
                before: &watch,
            };
            let gone = Cell::new(false);
            let mut v = Vcpu {
                shadow: Shadow::new(&h, shape, 1, Some(RESERVED)),
                h,
                gone: &gone,
            };
            v.enter(0);
            hold(&mut v, 0, NEAR);
            map(&machine, 0, NEAR, 0);
            let near = Op::Range {
                asid: Some(1),
                va: NEAR,
                len: PAGE,
            };
            other.borrow_mut().invalidate(&writer, near);
            machine.world().drain(0, usize::MAX);
            left.set(Some(point));
            // It may wait for the writer, but not take what is there for the entry it looks for.
            let answered = catch_unwind(AssertUnwindSafe(|| v.shadow.answer(&v.h)));
            left.set(None);
            if answered.is_ok() {
                finished += 1;
                assert_eq!(
                    v.reach(NEAR),
                    None,
                    "step {point}, {writes} of the writer's"
                );
            }
        }
    }
    assert!(finished > 0);
}

/// Has the window's block in use, and in it a table that the vCPU keeps: a store to that is what splits the block.
fn keep_a_table(v: &mut Vcpu<'_>) {
    v.enter(0);
    map(v.h.on.machine, 0, KERNEL, (MEMORY + PAGE) | OPEN);
    assert!(v.fill(0, KERNEL));
    for _ in 0..6 {
        v.look();
    }
    assert!(v.fill(0, TABLES));
    assert_eq!(v.reach(TABLES), Some(TABLES_AT));
}

/// Has a writable mapping of the table that maps `va`.
fn store_to_table_of(v: &mut Vcpu<'_>, va: u64) {
    let entry = v.h.on.machine.world().guest.entry_of(0, va);
    v.fill_for(0, TABLES + (entry - TABLES_AT), Access::Write);
}

fn split(v: &mut Vcpu<'_>) {
    keep_a_table(v);
    store_to_table_of(v, KERNEL);
    // Its pages are in the TLB by themselves from here on.
    assert_eq!(v.reach(TABLES), Some(TABLES_AT));
    let on = v.h.on;
    on.machine.world().push(on.cpu, Pending::Table(MARK, 1));
}

/// How often the one that unmaps the window had to wait.
fn waits_for_window(
    frames: usize,
    before: impl Fn(&mut Vcpu<'_>),
    during: impl Fn(&mut Vcpu<'_>),
) -> usize {
    let counts = at_every_point((0, TABLES), frames, before, during);
    assert!(counts.0 + counts.1 > 0);
    counts.1
}

fn while_a_block_that_has_it_is_split_or_was(frames: usize) {
    let mut waited = waits_for_window(frames, keep_a_table, |v| store_to_table_of(v, KERNEL));
    waited += waits_for_window(frames, split, |v| store_to_table_of(v, NEAR));
    assert!(waited > 0);
}

/// The same with a table of its own for each of some more, which takes many more steps.
fn while_a_block_that_has_it_is_split_and_much_is_filled(frames: usize) {
    let waited = waits_for_window(frames, split, |v| {
        for n in 1..8 {
            let va = NEAR + n * (2 << 20);
            map(v.h.on.machine, 0, va, MEMORY | OPEN);
            v.fill_for(0, va, Access::Write);
        }
        store_to_table_of(v, FAR);
    });
    assert!(waited > 0);
}

/// As few frames as there may be.
const SHORT: usize = 16;
const ROOM: usize = 40;

#[test]
fn while_a_block_that_has_it_is_split_or_was_and_room_is_short() {
    while_a_block_that_has_it_is_split_or_was(SHORT);
}

#[test]
fn while_a_block_that_has_it_is_split_or_was_and_there_is_room() {
    while_a_block_that_has_it_is_split_or_was(ROOM);
}

#[test]
fn while_much_is_filled_and_room_is_short() {
    while_a_block_that_has_it_is_split_and_much_is_filled(SHORT);
}

#[test]
fn while_much_is_filled_and_there_is_room() {
    while_a_block_that_has_it_is_split_and_much_is_filled(ROOM);
}

#[test]
fn while_a_split_block_that_has_it_goes_or_becomes_something_else() {
    let entry_is = |v: &Vcpu<'_>, value: fn(u64) -> u64| {
        let entry = window_entry(v.h.on.machine);
        let mut w = v.h.on.machine.world();
        // Not if it is gone already.
        if let Some(entry) = w.tables.get_mut(&entry).filter(|entry| **entry != 0) {
            *entry = value(*entry);
        }
    };
    let mut waited = waits_for_window(40, split, |v| v.look());
    waited += waits_for_window(40, split, |v| v.enter(1));
    // Pages where the block was.
    waited += waits_for_window(40, split, |v| {
        let table = SPARE_TABLE + 9 * 8;
        let mut w = v.h.on.machine.world();
        w.tables.insert(table, MEMORY | OPEN);
        drop(w);
        entry_is(v, |_| SPARE_TABLE | 3);
        v.fill(0, TABLES + 9 * PAGE);
    });
    // Another block, which only lets be read.
    waited += waits_for_window(40, split, |v| {
        entry_is(v, |entry| entry | 1 << 7);
        v.fill(0, TABLES + 9 * PAGE);
        v.fill(0, TABLES + PAGE);
    });
    waited += waits_for_window(40, split, |v| {
        let machine = v.h.on.machine;
        let regime = machine.world().guest.spaces[0].regime;
        let at = machine.world().guest.entry_of(0, NEAR);
        let gone = v.gone;
        v.shadow.by_hand_with(&v.h, |shadow, h| {
            let was_gone = gone.get();
            let found = walk(h, &regime, TABLES + (at - TABLES_AT), false).is_ok();
            if found {
                shadow.writes(h, at);
            }
            (h.before)(false);
            let went = found && was_gone != gone.get();
            assert!(!went, "a page went under an access");
        });
    });
    assert!(waited > 0);
}

/// One vCPU moves a page of the kernel's or a program's, or a table with it by an entry of the first or the second level, and
/// another does a `TLBI` of all for itself, each time that one of them has gone a step further. Once the store is there to see,
/// the next `TLBI` of the other has to find it.
#[test]
fn a_store_to_a_table_is_found_by_the_next_tlbi_of_all() {
    finds_a_store(KERNEL, 3);
    finds_a_store(NEAR, 3);
}

#[test]
fn a_store_above_the_last_level_is_found_by_the_next_tlbi_of_all() {
    finds_a_store(KERNEL, 2);
    finds_a_store(NEAR, 2);
}

/// Then the new table of the second level has to be watched as the old one was.
#[test]
fn a_store_to_the_first_table_is_found_by_the_next_tlbi_of_all() {
    finds_a_store(KERNEL, 1);
    finds_a_store(NEAR, 1);
}

fn finds_a_store(va: u64, level: u32) {
    let is_high = va == KERNEL;
    let new = if level < 3 {
        SPARE_TABLE | 3
    } else {
        (MEMORY + 5 * PAGE) | OPEN
    };
    // Looks in the middle of a write that found what was there to see, and stores in the middle of a look.
    let found = [Cell::new(0), Cell::new(0)];
    let ways = WINDOWS.into_iter().map(Some).chain([None]);
    let ways = ways.flat_map(|way| [(way, false, None), (way, true, None)]);
    // The writer has few frames, and as many tables of the low half: with some number of them there is none for the split.
    let full = (4..12).map(|tables| (Some(WINDOWS[0]), true, Some(tables)));
    // Some of the windows are below the entry of the first level too.
    let stays = |way: &(Option<u64>, _, _)| {
        level > 1 || way.0.is_none_or(|window| (window >> 63 != 0) != is_high)
    };
    for (window, forwards, tables) in ways.chain(full).filter(stays) {
        // Which of the two goes on at each step of the other's.
        // `new_table`: the looker has forgotten what it has compared, and the writer does a `TLBI` of its own behind the store.
        for (looker_stops, new_table) in
            [(true, false), (true, true), (false, false), (false, true)]
        {
            for (point, out) in (0..).flat_map(|point| [(point, 0), (point, usize::MAX)]) {
                let frames = if tables.is_some() { 16 } else { 60 };
                let (machine, shape) = machine_of(1, true, frames, 2);
                machine.world().forwards = forwards;
                map(&machine, 0, va, MEMORY | OPEN);
                // The spare page as a table of the second level leads to a table of the last one that has nothing for this
                // address yet. Were it that table too, a store to the one would show by the other.
                let second = SPARE_TABLE + (va >> 25 & 0x7ff) * 8;
                let other = if is_high { NEAR } else { KERNEL };
                let last = machine.world().guest.entry_of(0, other);
                assert_eq!(last % PAGE, 0);
                if level == 1 {
                    machine.world().tables.insert(second, last | 3);
                }
                let Space { key, regime } = machine.world().guest.spaces[0];
                let root = if is_high {
                    regime.high.unwrap().table
                } else {
                    key.table
                };
                let entry = match level {
                    1 => root + (va >> 36 & 0x7ff) * 8,
                    2 => machine.world().guest.table_above(0, va) + (va >> 25 & 0x7ff) * 8,
                    _ => machine.world().guest.entry_of(0, va),
                };
                // The levels above the last are walked at each look in the low half, and never kept.
                let table = if is_high {
                    entry
                } else {
                    machine.world().guest.entry_of(0, va)
                };
                let on = |cpu| On {
                    machine: &machine,
                    cpu,
                };
                let regime = machine.world().guest.spaces[0].regime;
                let nothing = |_| {};
                let plain = |cpu| Watched {
                    on: on(cpu),
                    before: &nothing,
                };
                let shadow = |cpu| {
                    let h = plain(cpu);
                    let mut shadow = Shadow::new(&h, shape, cpu, Some(RESERVED));
                    let Space { key, regime } = machine.world().guest.spaces[0];
                    assert_eq!(shadow.enter(&h, &regime, key), Ok(()));
                    RefCell::new(shadow)
                };
                let (looker, writer) = (shadow(0), shadow(1));
                let look = |h: &Watched<'_>| {
                    let mut shadow = looker.borrow_mut();
                    shadow.invalidate_here(h, &regime, Op::All);
                };
                let write = |h: &Watched<'_>, at: u64, value: u64| {
                    let store = || on(1).step().push(1, Pending::Table(at, value));
                    let mut shadow = writer.borrow_mut();
                    let Some(window) = window else {
                        return shadow.by_hand_with(h, |shadow, h| {
                            shadow.writes(h, at);
                            h.step();
                            store();
                        });
                    };
                    let va = window + (at - TABLES_AT);
                    while (machine.world().translate(1, va, true, false, true)).is_none() {
                        let filled = shadow.fill(h, &regime, va, Access::Write, false, false);
                        assert_eq!(filled, Ok(Filled::Mapped));
                    }
                    h.step();
                    store();
                };
                let reach = || {
                    let filled = looker.borrow_mut().fill(
                        &plain(0),
                        &regime,
                        va,
                        Access::Read,
                        false,
                        false,
                    );
                    assert_eq!(filled, Ok(Filled::Mapped));
                };
                // Until nobody can write to them unseen.
                let keep = |all: &[u64]| {
                    let are_kept = || all.iter().all(|&at| machine.world().keepers(at) == 2);
                    let mut left = 100;
                    while !are_kept() {
                        left -= 1;
                        assert!(
                            left > 0,
                            "level {level}, {window:x?}: a table is never kept"
                        );
                        look(&plain(0));
                        // What it asks for is there for the other one to see.
                        machine.world().drain(0, usize::MAX);
                        let mut writer = writer.borrow_mut();
                        writer.invalidate_here(&plain(1), &regime, Op::All);
                    }
                };
                // Both have mappings, the writer one that writes.
                reach();
                // The entry behind it may be a window's.
                write(&plain(1), entry + 64, 0);
                keep(&[table]);
                for n in 0..tables.unwrap_or(0) {
                    let va = NEAR + (n + 1) * (2 << 20);
                    map(&machine, 0, va, MEMORY | OPEN);
                    let mut shadow = writer.borrow_mut();
                    let filled = shadow.fill(&plain(1), &regime, va, Access::Read, false, false);
                    assert_eq!(filled, Ok(Filled::Mapped));
                }
                if new_table {
                    looker.borrow_mut().drop_all(&plain(0));
                    reach();
                }
                machine.world().drain(0, usize::MAX);
                machine.world().drain(1, usize::MAX);
                keep(&[table]);
                assert!(
                    machine
                        .world()
                        .translate(0, va, false, false, true)
                        .is_some()
                );

                let check = |machine: &Machine, there: bool| {
                    let mut w = machine.world();
                    let reached = w.translate(0, va, false, false, true);
                    assert!(!there || reached.is_none(), "a store went unseen");
                };
                let (left, fired) = (Cell::new(Some(point)), Cell::new(false));
                let meanwhile = |_| {
                    match left.get() {
                        Some(0) => left.set(None),
                        Some(n) => return left.set(Some(n - 1)),
                        None => return,
                    }
                    fired.set(true);
                    if looker_stops {
                        machine.world().drain(0, out);
                        write(&plain(1), entry, new);
                        if new_table {
                            writer
                                .borrow_mut()
                                .invalidate_here(&plain(1), &regime, Op::All);
                        }
                        machine.world().drain(1, out);
                    } else {
                        machine.world().drain(1, out);
                        let there = machine.world().tables[&entry] == new;
                        look(&plain(0));
                        check(&machine, there);
                        found[0].set(found[0].get() + usize::from(there));
                    }
                };
                let h = Watched {
                    on: on(if looker_stops { 0 } else { 1 }),
                    before: &meanwhile,
                };
                if looker_stops {
                    look(&h);
                } else {
                    write(&h, entry, new);
                }
                left.set(None);
                if !fired.get() {
                    break;
                }
                machine.world().drain(1, usize::MAX);
                look(&plain(0));
                check(&machine, true);
                found[1].set(found[1].get() + usize::from(looker_stops));
                if level == 1 {
                    write(&plain(1), last, MEMORY | OPEN);
                    machine.world().drain(1, usize::MAX);
                    look(&plain(0));
                    reach();
                    keep(&[second, last][usize::from(!is_high)..]);
                    write(&plain(1), second, 0);
                    machine.world().drain(1, usize::MAX);
                    look(&plain(0));
                    check(&machine, true);
                }
            }
        }
    }
    assert!(found.iter().all(|n| n.get() > 0), "{found:?}");
}

/// Pages of the kernel's by [`LONELY_TABLE`].
const LONELY: u64 = KERNEL + (5 << 25);

/// A page has no entry any more, and a pass of one vCPU takes it out of those that it keeps and makes its block whole. Meanwhile it is a table
/// again: another vCPU writes an entry there, and a third one has the page behind it and begins to keep the table. One of
/// the three stops at each of its steps, and the other two do all of theirs. Whoever writes there later, any of them finds it at its next `TLBI`.
#[test]
fn a_store_is_found_while_a_block_is_made_whole_and_another_begins_to_watch_there() {
    /// Of the first one, so that its pass comes to an end.
    const LOOKS: usize = 4;
    /// All of them take minutes. What is written in one go is a line of eight entries at least.
    const STEPS: usize = 5;
    let new = |n: u64| (MEMORY + n * PAGE) | OPEN;
    let mut made_whole = 0;
    for (stops, first, out) in (0..3).flat_map(|n| {
        [0, 1]
            .into_iter()
            .flat_map(move |first| [(n, first, 0), (n, first, usize::MAX)])
    }) {
        for point in (first..).step_by(STEPS) {
            let (machine, shape) = machine_of(1, true, 60, 3);
            map(&machine, 0, KERNEL, MEMORY | OPEN);
            map(&machine, 0, PRIVATE + 3 * PAGE, MEMORY | OPEN);
            let link = machine.world().guest.table_above(0, KERNEL) + (LONELY >> 25 & 0x7ff) * 8;
            machine
                .world()
                .tables
                .extend([(link, LONELY_TABLE | 3), (LONELY_TABLE, new(0))]);
            let regime = machine.world().guest.spaces[0].regime;
            let nothing = |_| {};
            let plain = |cpu| Watched {
                on: On {
                    machine: &machine,
                    cpu,
                },
                before: &nothing,
            };
            let shadows: Vec<_> = (0..3)
                .map(|cpu| {
                    let mut shadow = Shadow::new(&plain(cpu), shape, cpu, Some(RESERVED));
                    let Space { key, regime } = machine.world().guest.spaces[0];
                    assert_eq!(shadow.enter(&plain(cpu), &regime, key), Ok(()));
                    RefCell::new(shadow)
                })
                .collect();
            let look = |h: &Watched<'_>| {
                let mut shadow = shadows[h.on.cpu].borrow_mut();
                shadow.invalidate_here(h, &regime, Op::All);
            };
            let read = |h: &Watched<'_>, va: u64| {
                let mut shadow = shadows[h.on.cpu].borrow_mut();
                let _ = shadow.fill(h, &regime, va, Access::Read, false, false);
            };
            let write = |h: &Watched<'_>, value: u64| {
                let (cpu, va) = (h.on.cpu, WINDOWS[0] + (LONELY_TABLE - TABLES_AT));
                let mut shadow = shadows[cpu].borrow_mut();
                while (machine.world().translate(cpu, va, true, false, true)).is_none() {
                    let filled = shadow.fill(h, &regime, va, Access::Write, false, false);
                    assert_eq!(filled, Ok(Filled::Mapped));
                }
                h.step();
                h.on.step().push(cpu, Pending::Table(LONELY_TABLE, value));
            };
            let all_look = |times: usize| {
                for cpu in (0..times).flat_map(|_| 0..3) {
                    look(&plain(cpu));
                    machine.world().drain(cpu, usize::MAX);
                }
            };
            let split = |cpu: usize| {
                let w = machine.world();
                let load = |word| w.load(cpu, word);
                shadows[cpu]
                    .borrow()
                    .check_tables(w.frames_at(cpu), load)
                    .unwrap()
            };
            // All three have their block split for a table that all keep, which then has no entry.
            for cpu in 0..3 {
                read(&plain(cpu), KERNEL);
                read(&plain(cpu), LONELY);
            }
            all_look(12);
            for cpu in 0..3 {
                write(&plain(cpu), new(0));
                machine.world().drain(cpu, usize::MAX);
            }
            all_look(6);
            write(&plain(2), 0);
            machine.world().drain(2, usize::MAX);
            all_look(6);
            assert_eq!(machine.world().keepers(LONELY_TABLE), 3);
            assert_eq!([0, 1, 2].map(split), [1; 3]);
            // Somebody asks for another table, so that the first one begins a pass.
            read(&plain(1), PRIVATE + 3 * PAGE);
            for _ in 0..3 {
                look(&plain(1));
            }
            machine.world().drain(1, usize::MAX);

            let act = |h: &Watched<'_>| match h.on.cpu {
                0 => (0..LOOKS).for_each(|_| look(h)),
                1 => {
                    read(h, LONELY);
                    (0..3).for_each(|_| look(h));
                }
                _ => write(h, new(1)),
            };
            let (left, fired) = (Cell::new(Some(point)), Cell::new(false));
            let meanwhile = |_| {
                match left.get() {
                    Some(0) => left.set(None),
                    Some(n) => return left.set(Some(n - 1)),
                    None => return,
                }
                fired.set(true);
                machine.world().drain(stops, out);
                let others = [(stops + 1 + first) % 3, (stops + 2 - first) % 3];
                for cpu in others {
                    act(&plain(cpu));
                    machine.world().drain(cpu, out);
                }
            };
            act(&Watched {
                on: plain(stops).on,
                before: &meanwhile,
            });
            left.set(None);
            if !fired.get() {
                break;
            }
            (0..3).for_each(|cpu| machine.world().drain(cpu, usize::MAX));
            made_whole += usize::from(split(0) == 0);
            // Whether they keep it already, are about to or not yet.
            let mut entry = 1;
            for times in [0, 1, 1, 6] {
                all_look(times);
                for writer in 0..3 {
                    (0..3).for_each(|cpu| read(&plain(cpu), LONELY));
                    let old = MEMORY + entry * PAGE;
                    entry += 1;
                    write(&plain(writer), new(entry));
                    machine.world().drain(writer, usize::MAX);
                    for cpu in 0..3 {
                        look(&plain(cpu));
                        let reached = machine.world().translate(cpu, LONELY, false, false, true);
                        assert_ne!(
                            reached,
                            Some(old + MEMORY_MOVED),
                            "{stops} stopped at {point}, {writer} wrote, and {cpu} didn't see it"
                        );
                    }
                }
            }
        }
    }
    assert!(made_whole > 0);
}

/// Another vCPU asks at one step after another whether this one is out, with none, one or all of its stores there by then. How often it had
/// no need to wait, how often it had, and how often it had sent this one an interrupt.
fn asked_at_every_point(during: impl Fn(&mut Vcpu<'_>)) -> (usize, usize, usize) {
    let (mut free, mut waited, mut sent) = (0, 0, 0);
    for out in [0, 1, usize::MAX] {
        for point in 0.. {
            let (machine, shape) = machine_of(1, true, 24, 2);
            let on = |cpu| On {
                machine: &machine,
                cpu,
            };
            let asks = Watched {
                on: on(0),
                before: &|waits| {
                    if waits {
                        resume_unwind(Box::new(Waits));
                    }
                },
            };
            let other = Shadow::new(&asks, shape, 0, Some(RESERVED));
            let (left, gone, fired) = (Cell::new(None), Cell::new(false), Cell::new(false));
            let watch = |_| {
                match left.get() {
                    Some(0) => left.set(None),
                    Some(n) => return left.set(Some(n - 1)),
                    None => return,
                }
                fired.set(true);
                machine.world().drain(1, out);
                let done =
                    catch_unwind(AssertUnwindSafe(|| other.wait_until_alone(&asks, || true)));
                gone.set(done.is_ok());
            };
            let h = Watched {
                on: on(1),
                before: &watch,
            };
            let mut v = Vcpu {
                shadow: Shadow::new(&h, shape, 1, Some(RESERVED)),
                h,
                gone: &gone,
            };
            v.enter(0);
            v.shadow.sleep(&v.h);
            v.h.fence();
            left.set(Some(point));
            during(&mut v);
            left.set(None);
            if !fired.get() {
                break;
            }
            *if gone.get() { &mut free } else { &mut waited } += 1;
            sent += usize::from(machine.world().cpus[1].interrupt);
        }
    }
    (free, waited, sent)
}

/// For a pair of exclusives that something comes between. Who comes in later sees that he is to stay out, and nobody asks him here.
#[test]
fn whoever_is_to_be_alone_waits_for_code_and_for_what_is_done_by_hand() {
    let is_there = |v: &Vcpu<'_>| {
        let before = v.gone.get();
        // What it does there, and a moment before it.
        (v.h.before)(false);
        assert_eq!(before, v.gone.get(), "the other thinks that it is alone");
    };
    let (free, waited, sent) = asked_at_every_point(|v| {
        v.shadow.wake(&v.h);
        is_there(v);
        v.shadow.sleep(&v.h);
        v.h.fence();
    });
    assert!(free > 0 && waited > 0, "in code: {free} {waited}");
    // Whoever hears that it is out of the guest goes on without it, and then it has to take an interrupt first.
    assert_eq!(sent, waited, "it waits for one that it hasn't asked");
    let (free, waited, _) = asked_at_every_point(|v| {
        let gone = v.gone;
        v.shadow.by_hand(&v.h, |h| {
            let before = gone.get();
            h.is_memory(0);
            (h.before)(false);
            assert_eq!(before, gone.get(), "the other thinks that it is alone");
        });
        v.h.fence();
    });
    assert!(free > 0 && waited > 0, "by hand: {free} {waited}");
}

/// The device may take seconds to answer, and meanwhile no such pair of anybody's was ever done. But what a program calls a device's may be
/// memory, and behind the device comes something else.
#[test]
fn whoever_is_to_be_alone_waits_for_nobody_at_a_device() {
    let nobody_waited = Cell::new(0);
    let is_read = |leads_to: u64| {
        asked_at_every_point(|v| {
            know_device_at(v, NEAR, leads_to);
            let regime = v.h.on.machine.world().guest.spaces[0].regime;
            read_device(v, NEAR, |found, went| {
                assert!(found);
                let is_memory = leads_to != MEMORY_ENDS;
                assert!(!is_memory || !went, "the other thinks that it is alone");
                nobody_waited.set(nobody_waited.get() + usize::from(went));
            });
            let gone = v.gone;
            v.shadow.by_hand(&v.h, |h| {
                let before = gone.get();
                let found = walk(h, &regime, FAR, false).is_ok();
                h.is_memory(0);
                (h.before)(false);
                assert!(
                    !found || before == gone.get(),
                    "the other thinks that it is alone"
                );
            });
            v.h.fence();
        })
    };
    let (free, waited, _) = is_read(MEMORY);
    assert!(free > 0 && waited > 0, "memory: {free} {waited}");
    assert_eq!(nobody_waited.get(), 0);
    let (free, waited, _) = is_read(MEMORY_ENDS);
    assert!(free > 0 && waited > 0, "a device: {free} {waited}");
    assert!(nobody_waited.get() > 0);
}

/// Nobody waits for longer than he wants to, and he is told that the others are not out.
#[test]
fn whoever_is_to_be_alone_can_stop_waiting() {
    let (machine, shape) = machine_of(1, true, 24, 2);
    let on = |cpu| Watched {
        on: On {
            machine: &machine,
            cpu,
        },
        before: &|_| (),
    };
    let (gone, asks) = (Cell::new(false), on(0));
    let alone = Shadow::new(&asks, shape, 0, Some(RESERVED));
    let is_alone = || {
        let turns = Cell::new(3);
        alone.wait_until_alone(&asks, || turns.replace(turns.get().max(1) - 1) != 0)
    };
    let mut v = Vcpu {
        shadow: Shadow::new(&on(1), shape, 1, Some(RESERVED)),
        h: on(1),
        gone: &gone,
    };
    v.enter(0);
    v.shadow.wake(&v.h);
    v.h.fence();
    assert!(!is_alone(), "in code");
    v.shadow.sleep(&v.h);
    v.h.fence();
    assert!(is_alone(), "it is out");
    v.shadow.by_hand(&v.h, |h| {
        h.fence();
        assert!(!is_alone(), "by hand");
    });
    v.h.fence();
    assert!(is_alone(), "that is done");
}

/// A look at a program's tables, with something changed at two of its steps, for each two that there are. `before` comes before it, `then` changes
/// something at the first of the two, or at the second, and `after` comes behind the look.
fn with_a_moment(
    before: impl Fn(&mut Vcpu<'_>, u64),
    then: impl Fn(&Machine, u64, bool),
    after: impl Fn(&mut Vcpu<'_>, u64, (usize, usize)),
) {
    // How many steps the look has, once that is known.
    let mut steps = usize::MAX;
    for from in 0.. {
        if from >= steps {
            break;
        }
        for to in from + 1.. {
            if to > steps {
                break;
            }
            steps = steps.min(look_with((from, to), &before, &then, &after));
        }
    }
    assert!(steps > 10);
}

/// One of these looks. How many steps it had.
fn look_with(
    (from, to): (usize, usize),
    before: impl Fn(&mut Vcpu<'_>, u64),
    then: impl Fn(&Machine, u64, bool),
    after: impl Fn(&mut Vcpu<'_>, u64, (usize, usize)),
) -> usize {
    let (machine, shape) = machine_of(1, true, 40, 1);
    let entry = machine.world().guest.entry_of(0, NEAR);
    let step = Cell::new(None);
    let at_a_step = |_| {
        if let Some(now) = step.get() {
            step.set(Some(now + 1));
            if now == from || now == to {
                then(&machine, entry, now == from);
            }
        }
    };
    let h = Watched {
        on: On {
            machine: &machine,
            cpu: 0,
        },
        before: &at_a_step,
    };
    let shadow = Shadow::new(&h, shape, 0, Some(RESERVED));
    let gone = Cell::new(false);
    let mut v = Vcpu {
        h,
        shadow,
        gone: &gone,
    };
    v.enter(0);
    before(&mut v, entry);
    step.set(Some(0));
    v.look();
    let steps = step.take().unwrap_or_default();
    after(&mut v, entry, (from, to));
    steps
}

/// Writes one of ARM's entries by hand.
fn write_by_hand(v: &mut Vcpu<'_>, at: u64, value: u64) {
    v.shadow
        .by_hand_with(&v.h, |shadow, h| shadow.writes(h, at));
    v.h.on.machine.world().tables.insert(at, value);
}

/// What the vCPU has by an entry that says something else for a moment is right at the end of the look, and has to be gone once the entry says that
/// for good.
#[test]
fn what_a_table_said_for_a_moment_is_not_taken_for_what_is_mapped() {
    let old = MEMORY | OPEN | NOT_GLOBAL;
    let new = (MEMORY + 50 * PAGE) | OPEN | NOT_GLOBAL;
    with_a_moment(
        |v, entry| {
            map(v.h.on.machine, 0, NEAR, old);
            assert!(v.fill(0, NEAR));
            // Something beside it is written before each look, so that the vCPU has a copy of the table.
            for _ in 0..6 {
                write_by_hand(v, entry + 8 * 100, 0);
                v.look();
            }
            write_by_hand(v, entry + 8 * 100, 0);
        },
        |machine, entry, is_first| {
            let says = if is_first { new } else { old };
            machine.world().tables.insert(entry, says);
        },
        |v, entry, steps| {
            write_by_hand(v, entry, new);
            v.look();
            assert_ne!(v.reach(NEAR), Some(MEMORY), "{steps:?}");
        },
    );
}

/// Nor does it say what another entry means that looks so: nobody may write to that page any more.
#[test]
fn what_a_table_said_for_a_moment_does_not_speak_for_a_page_beside() {
    const READ_ONLY: u64 = 1 << 7;
    let page = |n: u64| (MEMORY + n * PAGE) | OPEN | NOT_GLOBAL;
    with_a_moment(
        |v, entry| {
            for n in [0, 8] {
                map(v.h.on.machine, 0, NEAR + n * PAGE, page(n));
                assert!(v.fill(0, NEAR + n * PAGE));
            }
            write_by_hand(v, entry + 8 * 8, page(8) | READ_ONLY);
        },
        |machine, entry, is_first| {
            let more = if is_first { READ_ONLY } else { 0 };
            machine.world().tables.insert(entry, page(0) | more);
        },
        |v, _, steps| {
            let mut w = v.h.on.machine.world();
            let written = w.translate(0, NEAR + 8 * PAGE, true, false, true);
            assert_eq!(written, None, "{steps:?}");
        },
    );
}

/// The kernel has another table for the same pages while it is compared, and one that nobody has written to. What comes from that one goes again as the
/// first is back.
#[test]
fn a_table_that_came_as_another_was_to_be_compared_is_not_taken_for_that() {
    let steps = (0..).take_while(|&step| step < another_table_from(step, false));
    assert!(steps.count() > 10);
}

/// The same where what is mapped has been made from that one before, so that it is found to be right without a comparison.
#[test]
fn a_table_that_came_back_as_another_was_to_be_compared_is_not_taken_for_that() {
    let steps = (0..).take_while(|&step| step < another_table_from(step, true));
    assert!(steps.count() > 10);
}

/// The other table is there from this step of a look on, and, if it `was_there`, up to the last `TLBI` before. How many steps the look had.
fn another_table_from(step: usize, was_there: bool) -> usize {
    let link_of = |machine: &Machine| {
        machine.world().guest.table_above(0, KERNEL) + (KERNEL >> 25 & 0x7ff) * 8
    };
    let (place, page) = ((KERNEL >> 14 & 0x7ff) * 8, KERNEL + 5 * PAGE);
    let first = Cell::new(0);
    look_with(
        (step, usize::MAX),
        |v, _| {
            let machine = v.h.on.machine;
            map(machine, 0, KERNEL, MEMORY | OPEN);
            let entry = machine.world().guest.entry_of(0, KERNEL);
            first.set(entry - place);
            machine.world().tables.extend([
                (SPARE_TABLE + place, MEMORY | OPEN),
                (SPARE_TABLE + place + 5 * 8, (MEMORY + 5 * PAGE) | OPEN),
            ]);
            // Both are kept.
            for table in [SPARE_TABLE, first.get()] {
                write_by_hand(v, link_of(machine), table | 3);
                v.look();
                assert!(v.fill(0, KERNEL));
                for _ in 0..8 {
                    v.look();
                }
            }
            write_by_hand(v, entry, MEMORY | OPEN);
            if was_there {
                write_by_hand(v, link_of(machine), SPARE_TABLE | 3);
                for _ in 0..2 {
                    v.look_at(KERNEL, 1 << 25);
                }
                assert!(v.fill(0, page));
            }
            write_by_hand(v, link_of(machine), first.get() | 3);
        },
        |machine, _, _| {
            let link = link_of(machine);
            machine.world().tables.insert(link, SPARE_TABLE | 3);
        },
        |v, _, _| {
            v.fill(0, page);
            write_by_hand(v, link_of(v.h.on.machine), first.get() | 3);
            v.look();
            assert_eq!(v.reach(page), None, "{step}");
        },
    )
}
