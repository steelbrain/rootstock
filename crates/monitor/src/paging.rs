//! x86 page tables: the format, and the mapping of the monitor's own memory. All of it stays as it
//! is after the start, but for the pages of [`joined`](crate::joined), whose tables are there from the start.
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::heap::{reach, zeroed};
use crate::layout::{LARGE, PAGE};

pub(crate) const PRESENT: u64 = 1;
pub(crate) const WRITE: u64 = 1 << 1;
pub(crate) const USER: u64 = 1 << 2;
/// Every access goes to where the memory is, as it was asked for.
pub(crate) const UNCACHED: u64 = 1 << 3 | 1 << 4;
pub(crate) const LEAF: u64 = 1 << 7;
pub(crate) const GLOBAL: u64 = 1 << 8;
pub(crate) const NO_EXECUTE: u64 = 1 << 63;
/// The bits of an entry that are an address.
pub(crate) const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

/// Data of the monitor: ring 0 reads and writes it.
pub(crate) const DATA: u64 = PRESENT | WRITE | GLOBAL | NO_EXECUTE;
pub(crate) const CONSTANTS: u64 = PRESENT | GLOBAL | NO_EXECUTE;
pub(crate) const TEXT: u64 = PRESENT | GLOBAL;
/// What ring 3 may write, and what it may only read. PAN keeps ring 0 from both, so the monitor has
/// another address for each.
pub(crate) const USER_DATA: u64 = DATA | USER;
pub(crate) const USER_CONSTANTS: u64 = CONSTANTS | USER;
/// What ring 3 may run. SMEP keeps ring 0 from it.
pub(crate) const USER_TEXT: u64 = TEXT | USER;

/// The entry for `va` in the table at `table`, which is of `level`: 4 at the top, 1 for pages.
pub(crate) fn entry(table: u64, va: u64, level: u32) -> *mut u64 {
    let index = va >> (12 + 9 * (level - 1)) & 511;
    reach(table + index * 8).cast()
}

/// No frames are left, or something is mapped there already.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Error {
    Memory,
    Taken(u64),
}

/// The top-level table whose lower ones all vCPUs have by copies of those at the top: what is added to these from then on, others don't see.
static COPIED: AtomicU64 = AtomicU64::new(0);

/// Nothing may be added under `root` from now on, but below tables that are there.
pub(crate) fn is_copied(root: u64) {
    COPIED.store(root, Relaxed);
}

/// Hangs an empty table for the 2 MiB from `va` on under the top-level table `root`.
///
/// # Safety
/// As for [`map`]. The table is a frame of ours that nothing else uses.
pub(crate) unsafe fn hang(root: u64, va: u64, table: u64) -> Result<(), Error> {
    assert!(va.is_multiple_of(LARGE) && table.is_multiple_of(PAGE));
    // SAFETY: the caller's.
    let e = unsafe { lead_to(root, va)? };
    // SAFETY: an entry of one of our tables.
    if unsafe { e.read() } != 0 {
        return Err(Error::Taken(va));
    }
    // SAFETY: as above.
    unsafe { e.write(table | PRESENT | WRITE) };
    Ok(())
}

/// The entry for the 2 MiB from `va` on under the top-level table `root`, with new tables above it where there are none.
///
/// # Safety
/// As for [`map`].
pub(crate) unsafe fn lead_to(root: u64, va: u64) -> Result<*mut u64, Error> {
    let mut above = root;
    for level in [4, 3] {
        let e = entry(above, va, level);
        // SAFETY: `above` is one of our tables.
        let mut value = unsafe { e.read() };
        if value == 0 {
            assert!(
                root != COPIED.load(Relaxed),
                "a table for {va:#x} that not all vCPUs have"
            );
            value = zeroed(0).ok_or(Error::Memory)? | PRESENT | WRITE;
            // SAFETY: as above.
            unsafe { e.write(value) };
        }
        above = value & ADDRESS;
    }
    Ok(entry(above, va, 2))
}

/// Maps `len` bytes from `va` to `pa` under the top-level table `own` alone, whose vCPU has all else that `shared` has in the 512 GiB around
/// them: of each table on the way there `own` gets a copy, which leads to the same ones below it.
///
/// # Safety
/// As for [`map`]. Nothing may be added to those of `shared`'s tables from here on.
pub(crate) unsafe fn map_own(
    (shared, own): (u64, u64),
    va: u64,
    pa: u64,
    len: u64,
    flags: u64,
) -> Result<(), Error> {
    assert!((va | pa | len).is_multiple_of(PAGE));
    for at in (0..len).step_by(PAGE as usize) {
        let (va, pa) = (va + at, pa + at);
        let (mut everybodys, mut table) = (Some(shared), own);
        for level in [4, 3, 2] {
            // SAFETY: an entry of one of our tables.
            let its = everybodys.map_or(0, |table| unsafe { entry(table, va, level).read() });
            let e = entry(table, va, level);
            // SAFETY: as above.
            let mut value = unsafe { e.read() };
            if (value | its) & LEAF != 0 {
                return Err(Error::Taken(va));
            }
            if value == 0 || value & ADDRESS == its & ADDRESS {
                let new = zeroed(0).ok_or(Error::Memory)?;
                if its != 0 {
                    // SAFETY: a table of ours each, and the new one is nobody else's.
                    unsafe {
                        reach(new).copy_from_nonoverlapping(reach(its & ADDRESS), PAGE as usize);
                    }
                }
                value = new | its & !ADDRESS | PRESENT | WRITE;
            }
            value |= flags & USER;
            // SAFETY: as above.
            unsafe { e.write(value) };
            everybodys = (its != 0).then_some(its & ADDRESS);
            table = value & ADDRESS;
        }
        let e = entry(table, va, 1);
        // SAFETY: as above.
        if unsafe { e.read() } != 0 {
            return Err(Error::Taken(va));
        }
        // SAFETY: as above.
        unsafe { e.write(pa | flags) };
    }
    Ok(())
}

/// Where the page at `va` is under the top-level table `root`, which has it as one of 4 KiB.
///
/// # Safety
/// The tables under `root` are ours and no vCPU changes them now.
pub(crate) unsafe fn physical(root: u64, va: u64) -> Option<u64> {
    let mut table = root;
    for level in [4, 3, 2, 1] {
        // SAFETY: `table` is one of our tables.
        let value = unsafe { entry(table, va, level).read() };
        if value & PRESENT == 0 || level > 1 && value & LEAF != 0 {
            return None;
        }
        table = value & ADDRESS;
    }
    Some(table)
}

/// Maps `len` bytes from `va` to `pa` under the top-level table `root`, with 2 MiB pages where both
/// addresses allow it. Once the vCPUs have [copies](is_copied) of `root`'s upper tables it is not for `root` any more.
///
/// # Safety
/// The tables under `root` are ours and no vCPU changes them now. What the new mapping gives access
/// to is the caller's to answer for.
pub(crate) unsafe fn map(root: u64, va: u64, pa: u64, len: u64, flags: u64) -> Result<(), Error> {
    assert!((va | pa | len).is_multiple_of(PAGE));
    assert!(
        root != COPIED.load(Relaxed),
        "a mapping of {va:#x} that not all vCPUs have"
    );
    let mut at = 0;
    while at < len {
        let (va, pa) = (va + at, pa + at);
        let large = (va | pa).is_multiple_of(LARGE) && len - at >= LARGE;
        let mut table = root;
        for level in (if large { 3..5 } else { 2..5 }).rev() {
            let e = entry(table, va, level);
            // SAFETY: `table` is one of our tables.
            let mut value = unsafe { e.read() };
            if value & PRESENT == 0 {
                let new = zeroed(0).ok_or(Error::Memory)?;
                value = new | PRESENT | WRITE | flags & USER;
                // SAFETY: as above.
                unsafe { e.write(value) };
            } else if value & LEAF != 0 {
                return Err(Error::Taken(va));
            } else if flags & USER & !value != 0 {
                // Ring 3 reaches a page only if every level lets it; the other pages' own bits still
                // keep it out of them.
                value |= USER;
                // SAFETY: as above.
                unsafe { e.write(value) };
            }
            table = value & ADDRESS;
        }
        let e = entry(table, va, if large { 2 } else { 1 });
        // SAFETY: `table` is one of our tables.
        if unsafe { e.read() } != 0 {
            return Err(Error::Taken(va));
        }
        // SAFETY: as above.
        unsafe { e.write(pa | flags | if large { LEAF } else { 0 }) };
        at += if large { LARGE } else { PAGE };
    }
    Ok(())
}
