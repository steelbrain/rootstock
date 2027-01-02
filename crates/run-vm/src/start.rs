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
    // The other half is the header's `reserved`.
    let version = at(16).map_or(0, u64::from_le_bytes) as u32;
    if version != abi::VERSION {
        return Err(Error::new(format!(
            "this monitor speaks version {version} and its starter {}: build both from one commit",
            abi::VERSION
        )));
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
