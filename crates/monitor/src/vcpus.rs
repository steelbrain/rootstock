//! Each vCPU's ARM registers and return stacks, as translated code reaches them.
//!
//! There are two windows on the same memory (docs/interfaces/rules.md, rules 5, 11 and 12). In ring 3's, a
//! program can write its `Cpu` and its return stack, only read `Shown`, and has no page where
//! `Private` would be. Ring 0's has all three parts, and the return stack of EL1. PAN forbids ring 0
//! the pages of ring 3, so the monitor uses its own window, or the address among all of its memory.
//!
//! Ring 0's window has all vCPUs. Ring 3's has the vCPU alone that it is on: each has [tables of its own](make_own) for the monitor's
//! slot, so a program can write to no other vCPU's registers, which may be the kernel's at that moment.
//!
//! | From a vCPU's place in a window | What |
//! |---|---|
//! | 0x1000 | [`Vcpu`] |
//! | 0x8000 | The return stack, 4096 pairs |
//! | 0x20000 | In ring 3's, to be read alone: its [`MarkSet`] |
//!
//! Every page not named here is unmapped.
use core::ops::Range;
use core::sync::atomic::{
    AtomicI64, AtomicU64,
    Ordering::{Relaxed, Release},
};

use abi::{Boot, Registers};
use cache::MarkSet;
use el1::Place;
use state::{Cpu, Shown, Vcpu};
use unit::Ctx;

use crate::heap::{reach, zeroed};
use crate::layout::{self, Layout, PAGE};
use crate::lock::Once;
use crate::paging::{CONSTANTS, DATA, Error, USER_CONSTANTS, USER_DATA, map, map_own};
use crate::{code, log, percpu, way};

/// Between one vCPU's place and the next.
pub(crate) const STRIDE: u64 = 0x40000;
pub(crate) const VCPU: u64 = 0x1000;
const RETURNS: u64 = 0x8000;
const RETURNS_LEN: u64 = 0x10000;
pub(crate) const MARKS: u64 = 0x20000;
const GIVEN: u64 = VCPU + state::GIVEN as u64;
const MARKS_LEN: u64 = size_of::<MarkSet>() as u64;

/// The level whose code runs, and so the ring and the window it uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum El {
    El0,
    El1,
}

impl El {
    pub(crate) fn of(ctx: Ctx) -> El {
        if ctx.has(Ctx::EL1) { El::El1 } else { El::El0 }
    }
}

/// Guest-physical addresses: of the [`Vcpu`]s, one after the other, of the return stacks, EL0's
/// and EL1's of each vCPU, and of what the VMM is shown.
#[derive(Clone, Copy)]
struct Memory {
    vcpus: u64,
    returns: u64,
    /// Of each vCPU, which pages of programs' own code it has found.
    marks: u64,
    /// Of each vCPU's [`abi::Registers`].
    shown: u64,
    /// How many interrupts each has taken, for the VMM.
    alive: u64,
    /// The last reading of the counter that any vCPU was given, if the host's own counters stand apart.
    given: Option<u64>,
}

static MEMORY: Once<Memory> = Once::new();

/// Makes the memory, and ring 0's window under the table `root`.
pub(crate) fn make(root: u64, l: &Layout, boot: &Boot) -> Result<(), Error> {
    let cpus = u64::from(boot.cpus);
    let block = |bytes: u64| {
        let frames = bytes.div_ceil(PAGE).next_power_of_two();
        zeroed(frames.ilog2() as usize).ok_or(Error::Memory)
    };
    let memory = Memory {
        vcpus: block(cpus * size_of::<Vcpu>() as u64)?,
        returns: block(cpus * 2 * RETURNS_LEN)?,
        marks: block(cpus * MARKS_LEN)?,
        // And of the monitor's own one, that says which park it knows.
        shown: block((cpus + 1) * size_of::<Registers>() as u64)?,
        alive: block((cpus + 1) * abi::ALIVE_STEP)?,
        given: match boot.clocks_apart {
            0 => None,
            _ => Some(block(PAGE)?),
        },
    };
    for n in 0..cpus {
        let at = memory.vcpus + n * size_of::<Vcpu>() as u64;
        let kernel = l.windows[El::El1 as usize] + n * STRIDE;
        let returns = memory.returns + n * 2 * RETURNS_LEN;
        // Ring 3 doesn't get it: what a program writes there would be every vCPU's time.
        let given = memory
            .given
            .map(|given| (kernel + GIVEN, given, PAGE, DATA));
        for (va, pa, len, flags) in [
            (kernel + VCPU, at, size_of::<Vcpu>() as u64, DATA),
            (kernel + RETURNS, returns + RETURNS_LEN, RETURNS_LEN, DATA),
            (
                kernel + MARKS,
                memory.marks + n * MARKS_LEN,
                MARKS_LEN,
                CONSTANTS,
            ),
        ]
        .into_iter()
        .chain(given)
        {
            // SAFETY: the tables are new, and ring 0's alone.
            unsafe { map(root, va, pa, len, flags)? };
        }
    }
    #[cfg(feature = "work")]
    log::log!(
        "work: of {cpus} vCPUs at {:#x}, every {:#x}",
        memory.vcpus + core::mem::offset_of!(Cpu, work) as u64,
        size_of::<Vcpu>()
    );
    MEMORY.set(memory);
    Ok(())
}

/// Makes each vCPU a top-level table, one behind the other: all that the monitor's slot has under `root`, ring 3's window of that vCPU, and [its
/// own data](percpu::alias). Gives where the first is.
///
/// Most tables below are everybody's, so this comes behind all that makes some under `root`.
pub(crate) fn make_own(root: u64, l: &Layout, cpus: u32) -> Result<u64, Error> {
    let memory = MEMORY.get();
    let (cpu, shown) = (size_of::<Cpu>() as u64, size_of::<Shown>() as u64);
    let frames = (cpus as usize).next_power_of_two();
    let tops = zeroed(frames.ilog2() as usize).ok_or(Error::Memory)?;
    for n in 0..u64::from(cpus) {
        let top = tops + n * PAGE;
        let user = l.windows[El::El0 as usize] + n * STRIDE;
        percpu::alias((root, top), l, n as u32)?;
        let at = memory.vcpus + n * size_of::<Vcpu>() as u64;
        for (va, pa, len, flags) in [
            (user + VCPU, at, cpu, USER_DATA),
            (user + VCPU + cpu, at + cpu, shown, USER_CONSTANTS),
            (
                user + RETURNS,
                memory.returns + n * 2 * RETURNS_LEN,
                RETURNS_LEN,
                USER_DATA,
            ),
            (
                user + MARKS,
                memory.marks + n * MARKS_LEN,
                MARKS_LEN,
                USER_CONSTANTS,
            ),
        ] {
            // SAFETY: the tables are this vCPU's, and so is what ring 3 gets.
            unsafe { map_own((root, top), va, pa, len, flags)? };
        }
    }
    Ok(tops)
}

/// vCPU `number`'s registers, where code of `el` has them.
pub(crate) fn vcpu(number: u32, el: El) -> *mut Vcpu {
    (place(number, el) + VCPU) as *mut Vcpu
}

/// The last reading of the counter that any vCPU was given: [`state::Plan::apart`]. `None`: nobody has to look.
pub(crate) fn given() -> Option<&'static AtomicI64> {
    let given = MEMORY.get().given?;
    // SAFETY: `make` made it, for good, and all use is by atomics.
    Some(unsafe { &*reach(given).cast() })
}

/// Which runs of pages of code vCPU `number` may enter.
pub(crate) fn marks(number: u32) -> &'static MarkSet {
    let marks = reach(MEMORY.get().marks + u64::from(number) * MARKS_LEN);
    // SAFETY: `make` made it, for good, and all of it are atomics, which every vCPU uses as such.
    unsafe { &*marks.cast::<MarkSet>() }
}

/// Its return stack for `el`, where that level's code has it.
pub(crate) fn returns(number: u32, el: El) -> Range<u64> {
    let start = place(number, el) + RETURNS;
    start..start + RETURNS_LEN
}

/// The last pair of [`returns`], where the monitor can write it whatever PAN says.
pub(crate) fn last_pair(number: u32, el: El) -> *mut [u64; 2] {
    let end = (u64::from(number) * 2 + el as u64 + 1) * RETURNS_LEN;
    reach(MEMORY.get().returns + end - 16).cast()
}

/// The pair so many places above `rsp`, the host code and the ARM address, if that is in the return stack.
#[cfg(feature = "checks")]
pub(crate) fn pair(number: u32, el: El, rsp: u64, above: u64) -> Option<[u64; 2]> {
    let Range { start, end } = returns(number, el);
    let at = rsp.wrapping_add(above * 16);
    if !(start..end).contains(&at) || !at.is_multiple_of(16) {
        return None;
    }
    let from_last = (end - 16 - at) / 16;
    let pair = last_pair(number, el).wrapping_sub(from_last as usize);
    // SAFETY: the vCPU's own return stack, and it is in the monitor now.
    Some(unsafe { pair.read_volatile() })
}

/// `rsp` for an empty return stack: it points at a pair that no ARM address matches and whose code is
/// [`code::look_up`]. The pair is written here each time, as a program may have written over its own.
pub(crate) fn empty(number: u32, el: El) -> u64 {
    let lookup = code::look_up(el);
    // SAFETY: the vCPU's own return stack, and it is in the monitor now.
    unsafe { last_pair(number, el).write([1, lookup]) };
    returns(number, el).end - 16
}

/// `rsp` for the same access to an emptied return stack, if `va` is in one of the pages around it and
/// `rsp` got there too.
///
/// The stack holds whole pairs, so the first half of one is what finds no room, and starts over in an
/// empty stack. `rsp` may already have moved for it.
pub(crate) fn emptied(number: u32, el: El, va: u64, rsp: u64) -> Option<u64> {
    let Range { start, end } = returns(number, el);
    let near = |va: u64, of: u64| va.abs_diff(of) <= 16;
    let edge = if va < start && near(va, start) && near(rsp, start) {
        start
    } else if va >= end && near(va, end) && near(rsp, end) {
        end
    } else {
        return None;
    };
    Some(empty(number, el).wrapping_add(rsp).wrapping_sub(edge))
}

fn place(number: u32, el: El) -> u64 {
    layout::get().windows[el as usize] + u64::from(number) * STRIDE
}

/// Gives vCPU `number`'s registers their first values.
///
/// # Safety
/// Nobody uses them.
pub(crate) unsafe fn reset(number: u32) {
    // SAFETY: mapped by `make`, and the caller's.
    unsafe { vcpu(number, El::El1).write(Vcpu::RESET) };
    way::lead(number, false);
}

/// vCPU `number`, which is this one, has taken an interrupt: the VMM can see that it hasn't hung.
pub(crate) fn is_alive(number: u32) {
    let at = reach(MEMORY.get().alive + u64::from(number) * abi::ALIVE_STEP);
    // SAFETY: `make` made it, for good, with a place for each vCPU and the monitor's own.
    let taken = unsafe { &*at.cast::<AtomicU64>() };
    // Nobody else writes it.
    taken.store(taken.load(Relaxed).wrapping_add(1), Relaxed);
}

/// Tells the VMM where [`show`] puts the registers, and [`is_alive`] its numbers.
pub(crate) fn tell() {
    let shared = log::shared();
    shared.alive_at.store(MEMORY.get().alive, Release);
    shared
        .registers_size
        .store(size_of::<Registers>() as u64, Relaxed);
    shared.registers_at.store(MEMORY.get().shown, Release);
}

/// Puts vCPU `number`'s registers where the VMM reads them, with the address where it goes on, for the park with this number; `None` is a
/// vCPU that is switched off.
///
/// # Safety
/// This is that vCPU, and it is not in the call [`Parked`](abi::Call::Parked).
pub(crate) unsafe fn show(number: u32, parked: u32, vcpu: Option<(&Vcpu, u64)>) {
    let shown = Registers {
        parked,
        ..vcpu.map_or_else(Registers::default, |(vcpu, pc)| registers(vcpu, pc))
    };
    let to = reach(MEMORY.get().shown).cast::<Registers>();
    // SAFETY: `make` made room for each vCPU.
    let to = unsafe { to.add(number as usize) };
    // SAFETY: the VMM reads it only while the vCPU is in that call.
    unsafe { to.write(shown) };
}

fn registers(vcpu: &Vcpu, pc: u64) -> Registers {
    let (cpu, place) = (&vcpu.cpu, |place: Place| place.get(vcpu));
    let [sp_el0, sp_el1] = el1::stack_pointers(vcpu);
    Registers {
        x: cpu.x,
        sp_el0,
        sp_el1,
        pc,
        pstate: el1::pstate(vcpu),
        fpcr: cpu.fpcr,
        fpsr: cpu.fpsr(),
        v: cpu.v,
        tpidr_el0: cpu.tpidr_el0,
        tpidrro_el0: vcpu.shown.tpidrro_el0,
        tpidr_el1: vcpu.private.tpidr_el1,
        sctlr: place(Place::Sctlr),
        tcr: place(Place::Tcr),
        ttbr0: place(Place::Ttbr0),
        ttbr1: place(Place::Ttbr1),
        mair: place(Place::Mair),
        cpacr: place(Place::Cpacr),
        vbar: place(Place::Vbar),
        esr: place(Place::Esr),
        far: place(Place::Far),
        elr: place(Place::Elr),
        spsr: place(Place::Spsr),
        par: place(Place::Par),
        contextidr: place(Place::Contextidr),
        on: 1,
        parked: 0,
    }
}

const _: () = {
    // With a page between them that is not there, for a stack that runs out or over.
    assert!(VCPU + (size_of::<Vcpu>() as u64) < RETURNS && RETURNS + RETURNS_LEN < MARKS);
    assert!(MARKS + MARKS_LEN <= STRIDE);
    // Whole pairs, so that the first half of one is what finds no room.
    assert!(RETURNS_LEN.is_multiple_of(16));
};
