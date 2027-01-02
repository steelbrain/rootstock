//! What is in the monitor's memory at its first instruction, as `abi` lays it out: `Boot`, the first page tables and the image. The same on
//! every host.
use crate::Error;
use crate::places::{GICD, GICR};
use abi::{Boot, Shared, Span};

pub(crate) const MIB: u64 = 1 << 20;
pub(crate) const PAGE: u64 = 4096;
/// The first page tables: a top, one below it, and four with 2 MiB pages.
pub(crate) const TABLES: u64 = 0x1000;
pub(crate) const BOOT: u64 = 0x8000;
pub(crate) const SHARED: u64 = 0xc000;
pub(crate) const IMAGE: u64 = 2 * MIB;
/// Where the ARM machine's first 4 GiB are.
pub(crate) const LOW_BASE: u64 = 1 << 38;

/// Gives the monitor in the flat file `monitor` its places, and says where they end. `boot` has the lengths of the heap, the cache and the
/// state, and what the machine has.
pub(crate) fn place(monitor: &[u8], boot: &Boot) -> Result<(Boot, u64), Error> {
    let at = |field: usize| monitor.get(field..field + 8)?.try_into().ok();
    let magic = at(8).map(u64::from_le_bytes);
    let (Some(abi::MAGIC), Some(size)) = (magic, at(24).map(u64::from_le_bytes)) else {
        return Err(Error::new("the monitor's file has no header"));
    };
    let version = at(16).map_or(0, u64::from_le_bytes) as u32;
    if version != abi::VERSION {
        return Err(Error::new(format!(
            "this monitor speaks version {version} and its starter {}: build both from one commit",
            abi::VERSION
        )));
    }
    // `own_cpus`, which is the other half.
    let knows = at(16).map_or(0, u64::from_le_bytes) >> 32;
    if boot.clocks_apart != 0 && knows & u64::from(abi::CLOCKS_APART) == 0 {
        return Err(Error::new(
            "this monitor is from before there was any help for a PC whose CPUs have counters that differ: take a newer one",
        ));
    }
    let heap = IMAGE + size.next_multiple_of(2 * MIB);
    let cache = heap + boot.heap.len;
    let state = cache + boot.cache.len;
    let end = state + boot.state.len;
    if end > abi::LOW_END || monitor.len() as u64 > size {
        return Err(Error::new("the monitor, its heap and the cache don't fit"));
    }
    let boot = Boot {
        magic: abi::MAGIC,
        version: abi::VERSION,
        image: Span {
            at: IMAGE,
            len: size,
        },
        heap: Span {
            at: heap,
            ..boot.heap
        },
        cache: Span {
            at: cache,
            ..boot.cache
        },
        shared: Span {
            at: SHARED,
            len: size_of::<Shared>() as u64,
        },
        state: Span {
            at: state,
            ..boot.state
        },
        low_base: LOW_BASE,
        counter_hz: 24_000_000,
        pa_bits: 40,
        spis: 512,
        gicd: GICD,
        gicr: GICR,
        ..*boot
    };
    Ok((boot, end))
}

/// Writes all of that into new memory: `put` has the bytes for an address in the machine.
pub(crate) fn fill(
    monitor: &[u8],
    boot: &Boot,
    put: impl Fn(u64, &[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    // SAFETY: `Boot` is made of numbers without gaps, which `abi` checks field by field.
    put(BOOT, unsafe {
        std::slice::from_raw_parts((&raw const *boot).cast(), size_of::<Boot>())
    })?;
    put(IMAGE, monitor)?;
    let tables = [(0, TABLES + PAGE)].into_iter();
    let middle = (0..4).map(|n| (PAGE + n * 8, TABLES + (2 + n) * PAGE));
    for (offset, to) in tables.chain(middle) {
        put(TABLES + offset, &(to | 3).to_le_bytes())?;
    }
    for n in 0..2048 {
        let entry = (n * 2 * MIB) | 0x83;
        put(TABLES + 2 * PAGE + n * 8, &entry.to_le_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::mem::offset_of;

    /// The header of a monitor with these words in `own_cpus`.
    fn monitor(own_cpus: u32) -> Vec<u8> {
        let mut file = vec![0; PAGE as usize];
        let mut put = |at: usize, value: &[u8]| file[at..at + value.len()].copy_from_slice(value);
        put(
            offset_of!(abi::ImageHeader, magic),
            &abi::MAGIC.to_le_bytes(),
        );
        put(
            offset_of!(abi::ImageHeader, version),
            &abi::VERSION.to_le_bytes(),
        );
        put(
            offset_of!(abi::ImageHeader, own_cpus),
            &own_cpus.to_le_bytes(),
        );
        put(offset_of!(abi::ImageHeader, memory), &PAGE.to_le_bytes());
        file
    }

    /// The four pairs of old and new. A monitor from before doesn't say that it knows the field, and is taken where the host has one clock. A VMM
    /// from before writes a shorter `Boot` into memory that is all zero, and on such a host this one leaves the same there.
    #[test]
    fn a_monitor_from_before_is_refused_only_where_the_clocks_stand_apart() {
        /// How long it was before `clocks_apart`.
        const BEFORE: usize = 408;
        let [old, new] = [abi::NAMES_CPU, abi::NAMES_CPU | abi::CLOCKS_APART].map(monitor);
        let apart = Boot {
            clocks_apart: 1,
            ..Boot::default()
        };
        assert!(place(&old, &apart).is_err());
        assert!(place(&new, &apart).is_ok());
        for monitor in [old, new] {
            let (boot, _) = place(&monitor, &Boot::default()).unwrap();
            let written = RefCell::new(Vec::<u8>::new());
            fill(&monitor, &boot, |at, bytes| {
                if at == BOOT {
                    written.borrow_mut().extend(bytes);
                }
                Ok(())
            })
            .unwrap();
            assert!(written.borrow()[BEFORE..].iter().all(|byte| *byte == 0));
        }
    }
}
