//! The memory for translated code and lookup tables, and the stubs through which code leaves.
//!
//! EL0 and EL1 have a range each, as SMEP keeps ring 0 from running ring 3's pages: the stubs, then
//! the code, then the tables, all within reach of 4 bytes of displacement. Where code runs, no ring
//! can write it, and nobody can run the tables. The cache writes both through the monitor's window on
//! its own memory.
use core::ops::Range;
use core::ptr::NonNull;

use abi::Span;
use cache::{Addresses, Area, Gates, Level};
use unit::{Ctx, Stub};

use crate::heap::reach;
use crate::layout::{LARGE, Layout};
use crate::lock::Once;
use crate::paging::{CONSTANTS, Error, TEXT, USER_CONSTANTS, USER_TEXT, map};
use crate::shares;
use crate::vcpus::El;
use crate::{vcpus, way};

/// The stubs with a name, by their number.
const NAMED: [Stub; 24] = [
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
/// How many `Op`s and how many `Mem`s there can be. The translator has a few hundred at most.
const RARE: u32 = 1024;
/// The numbers of `Op(0)` and `Mem(0)`.
const OP: u32 = 32;
const MEM: u32 = OP + RARE;
/// In EL0's range, what [`way::land`] says has the place of this stub, which nothing else has.
const LAND: u32 = OP - 1;
/// In both ranges, [`way::look_up_code`] has the place of these.
const LOOK_UP: u32 = LAND - (way::LOOK_UP_LEN / STUB) as u32;
/// And [`way::shut`] that of these.
const SHUT: u32 = LOOK_UP - (way::SHUT_LEN / STUB) as u32;
const _: () = assert!(NAMED.len() <= SHUT as usize);

/// Bytes of one stub, and of all.
const STUB: usize = 32;
const STUBS: u64 = ((MEM + RARE) as usize * STUB).next_multiple_of(4096) as u64;
/// A range is no longer than this, so that all of it is in reach.
const RANGE_MAX: u64 = (1 << 31) - LARGE;

fn number(stub: Stub) -> Option<u32> {
    match stub {
        Stub::Op(n) => (u32::from(n) < RARE).then_some(OP + u32::from(n)),
        Stub::Mem(n) => (u32::from(n) < RARE).then_some(MEM + u32::from(n)),
        named => (0..)
            .zip(NAMED)
            .find_map(|(number, stub)| (stub == named).then_some(number)),
    }
}

/// The stub with this number.
pub(crate) fn stub(number: u32) -> Option<Stub> {
    match number {
        0..OP => NAMED.get(number as usize).copied(),
        OP..MEM => Some(Stub::Op((number - OP) as u16)),
        _ => (number < MEM + RARE).then_some(Stub::Mem((number - MEM) as u16)),
    }
}

/// One level's range.
#[derive(Clone, Copy)]
struct Part {
    /// Where the stubs run; the code follows.
    run: u64,
    /// The same, guest-physical.
    at: u64,
    /// Bytes of the stubs and the code; the tables follow.
    code: u64,
    tables: u64,
}

/// Where translated code finds its stubs: [`cache::Addresses`].
pub(crate) struct Code([Part; 2]);

static CODE: Once<Code> = Once::new();

pub(crate) fn get() -> &'static Code {
    CODE.get()
}

/// How many MiB before the end of the memory for code the kernel's begins, for the VMM to know.
pub(crate) const FROM_END: u32 = (shares::KERNELS >> 20) as u32;

/// EL0's part of the memory for code, and EL1's: that one ends where the memory does, at most.
fn spans(memory: Span) -> [Span; 2] {
    let kernel = shares::kernel(memory.len).min(RANGE_MAX) / LARGE * LARGE;
    let user = (memory.len - kernel).min(RANGE_MAX) / LARGE * LARGE;
    [(memory.at, user), (memory.at + user, kernel)].map(|(at, len)| Span { at, len })
}

/// Maps the code cache under the table `root`, and writes the stubs. `memory` is the VMM's to give.
pub(crate) fn make(root: u64, l: &Layout, memory: Span) -> Result<(), Error> {
    let spans = spans(memory);
    if spans[El::El1 as usize].len < 2 * LARGE {
        return Err(Error::Memory);
    }
    let part = |el: El| {
        let Span { at, len } = spans[el as usize];
        let tables = match el {
            El::El0 => shares::lookups_of_programs(len),
            El::El1 => shares::lookups(len),
        };
        // Whole large pages for both.
        let tables = tables.next_multiple_of(LARGE);
        Part {
            run: l.code[el as usize],
            at,
            code: len - tables,
            tables,
        }
    };
    let code = Code([part(El::El0), part(El::El1)]);
    let rights = [(USER_TEXT, USER_CONSTANTS), (TEXT, CONSTANTS)];
    for (part, (text, constants)) in code.0.iter().zip(rights) {
        // SAFETY: the tables are new. What can be run and read is code for that ring, and tables.
        unsafe { map(root, part.run, part.at, part.code, text)? };
        let (va, pa) = (part.run + part.code, part.at + part.code);
        // SAFETY: as above.
        unsafe { map(root, va, pa, part.tables, constants)? };
    }
    let levels = [
        (El::El0, way::stub_el0 as fn(u32, bool) -> [u8; STUB]),
        (El::El1, way::stub_el1),
    ];
    for (part, (el, bytes)) in code.0.iter().zip(levels) {
        // `int3` between the stubs.
        // SAFETY: the memory is ours, and nobody runs it yet.
        unsafe { reach(part.at).write_bytes(0xcc, STUBS as usize) };
        for number in 0..MEM + RARE {
            let Some(stub) = stub(number) else { continue };
            let to = reach(part.at + u64::from(number) * STUB as u64);
            // SAFETY: as above, and inside the stubs' part.
            unsafe { to.cast::<[u8; STUB]>().write(bytes(number, called(stub))) };
        }
        let to = reach(part.at + u64::from(LOOK_UP) * STUB as u64);
        let first = -((LOOK_UP as usize * STUB) as i32);
        // SAFETY: as above.
        unsafe {
            to.cast::<[u8; way::LOOK_UP_LEN]>()
                .write(way::look_up_code(el, first))
        };
        let to = reach(part.at + u64::from(SHUT) * STUB as u64);
        let walk = number(Stub::Walk).map_or(0, i64::from) - i64::from(SHUT);
        let walk = (walk * STUB as i64) as i32;
        // SAFETY: as above.
        unsafe {
            to.cast::<[u8; way::SHUT_LEN]>().write(way::shut(el, walk));
        };
    }
    let land = reach(code.0[El::El0 as usize].at + u64::from(LAND) * STUB as u64);
    // SAFETY: as above.
    unsafe { land.cast::<[u8; STUB]>().write(way::land()) };
    CODE.set(code);
    Ok(())
}

/// Where EL0 has [`way::land`].
pub(crate) fn land() -> u64 {
    range(El::El0).start + u64::from(LAND) * STUB as u64
}

/// Where `el` has [`way::look_up_code`].
pub(crate) fn look_up(el: El) -> u64 {
    range(el).start + u64::from(LOOK_UP) * STUB as u64
}

/// Whether the stub is called, and not jumped to.
fn called(stub: Stub) -> bool {
    !matches!(stub, Stub::Lookup | Stub::Walk)
}

/// Where code of `el` runs, its stubs included.
pub(crate) fn range(el: El) -> Range<u64> {
    let part = get().0[el as usize];
    part.run..part.run + part.code
}

/// The stub of EL0 that `at` is in.
pub(crate) fn stub_at(at: u64) -> Option<Stub> {
    let offset = at.wrapping_sub(range(El::El0).start);
    stub(u32::try_from(offset / STUB as u64).ok()?)
}

/// The cache's memory: EL0's, EL1's.
///
/// # Safety
/// For one cache only.
pub(crate) unsafe fn levels() -> Option<[Level; 2]> {
    let area = |at: u64, run: u64, len: u64| {
        let write = NonNull::new(reach(at))?;
        // SAFETY: the monitor's own memory, mapped for good, and the caller's word that nobody else
        // has it.
        unsafe { Area::new(write, run, len as usize) }
    };
    let level = |p: Part| {
        Some(Level {
            code: area(p.at + STUBS, p.run + STUBS, p.code - STUBS)?,
            tables: area(p.at + p.code, p.run + p.code, p.tables)?,
        })
    };
    let [user, kernel] = get().0;
    Some([level(user)?, level(kernel)?])
}

impl Addresses for Code {
    fn stub(&self, stub: Stub, ctx: Ctx) -> Option<u64> {
        let part = self.0[El::of(ctx) as usize];
        let number = match stub {
            Stub::Lookup => LOOK_UP,
            stub => number(stub)?,
        };
        Some(part.run + u64::from(number) * STUB as u64)
    }

    fn gates(&self, ctx: Ctx) -> Option<Gates> {
        Some(Gates {
            marks: (vcpus::MARKS - vcpus::VCPU) as u32 - state::BIAS as u32,
            walk: self.0[El::of(ctx) as usize].run + u64::from(SHUT) * STUB as u64,
        })
    }

    fn known(&self, _: u32, _: Ctx) -> Option<u64> {
        None
    }
}

/// The number of the stub that has the host address, in either range.
#[cfg(feature = "counts")]
pub(crate) fn number_at(at: u64) -> Option<u64> {
    let offset = [El::El0, El::El1].map(|el| at.wrapping_sub(range(el).start));
    let offset = offset.into_iter().find(|&offset| offset < STUBS)?;
    Some(offset / STUB as u64)
}

/// The byte at an address of the area where code runs, ring 3's too.
#[cfg(feature = "counts")]
pub(crate) fn byte_at(at: u64) -> u8 {
    let byte: u8;
    // SAFETY: the area is mapped for good, and any byte of it may be read. SMAP lets this through for the one instruction.
    unsafe {
        core::arch::asm!("stac", "mov {}, [{}]", "clac", out(reg_byte) byte, in(reg) at, options(nostack, readonly));
    }
    byte
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    #[test]
    fn the_kernels_code_begins_where_the_images_header_says() {
        let from_end = u64::from(FROM_END) * MIB;
        // Whatever the VMM gives, on a page or a large one, and wherever `shares::divide` has put the beginning.
        for len in [8 * from_end, 1000 * MIB, 1530 * MIB + 4096, 2000 * MIB] {
            let memory = Span { at: 640 * MIB, len };
            let [user, kernel] = spans(memory);
            assert_eq!(kernel.at, (memory.at + len - from_end) / LARGE * LARGE);
            assert_eq!(user.at + user.len, kernel.at);
        }
    }
}
