//! Page tables, and the programs' move to addresses of their own.
//!
//! The file runs at its physical address with the MMU off. [`climb`] turns the MMU on and goes on in the
//! high half, as an operating system's kernel does, with all memory and the devices at [`HIGH`] plus
//! their physical address. The low half is free then for the program.
use core::arch::asm;
use core::iter::once;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use abi::{MONITOR_SLOTS, WIDE_SLOT};
use bare::{LOAD, RAM};

use crate::start::Started;

/// Whether both halves have 48 bits of address.
pub(crate) const WIDE: bool = cfg!(feature = "wide");
/// Where physical address 0 is in the high half: in reach of 47 bits and of 39, or as Linux has it with 48.
pub(crate) const HIGH: u64 = if WIDE {
    0xffff_0000_0000_0000
} else {
    0xffff_ff80_0000_0000
};
/// The level of a root.
const FIRST: u32 = if WIDE { 0 } else { 1 };
/// Memory for tables and test pages: the rest of the RAM behind this.
const POOL: u64 = RAM + (64 << 20);
static USED: AtomicU64 = AtomicU64::new(0);

/// Descriptor bits.
pub(crate) const VALID: u64 = 1;
/// A table, or at level 3 a page; without it a block.
pub(crate) const TABLE: u64 = 1 << 1;
pub(crate) const DEVICE: u64 = 0 << 2;
pub(crate) const NORMAL: u64 = 1 << 2;
pub(crate) const UNCACHED: u64 = 2 << 2;
/// EL0 may as EL1 may.
pub(crate) const USER: u64 = 1 << 6;
pub(crate) const READ_ONLY: u64 = 1 << 7;
pub(crate) const SHARED: u64 = 3 << 8;
pub(crate) const ACCESSED: u64 = 1 << 10;
pub(crate) const NOT_GLOBAL: u64 = 1 << 11;
pub(crate) const CONTIGUOUS: u64 = 1 << 52;
pub(crate) const PXN: u64 = 1 << 53;
pub(crate) const UXN: u64 = 1 << 54;
/// Plain memory for EL1.
pub(crate) const MEMORY: u64 = VALID | NORMAL | SHARED | ACCESSED;
/// MAIR_EL1 as the three memory types above want it: device nGnRnE, write-back, not cached.
const MAIR: u64 = 0x44_ff00;

/// How far this code runs from its physical address: 0, or [`HIGH`].
pub(crate) fn offset() -> u64 {
    let start: u64;
    // SAFETY: only takes an address.
    unsafe {
        asm!("adrp {s}, _start", "add {s}, {s}, :lo12:_start", s = out(reg) start,
            options(nomem, nostack))
    };
    start - LOAD
}

/// The address by which this code reaches physical memory.
pub(crate) fn reach<T>(physical: u64) -> *mut T {
    (offset() + physical) as *mut T
}

/// The physical address of something of this program's own.
pub(crate) fn physical<T>(of: *const T) -> u64 {
    of as u64 - offset()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Granule {
    K4,
    K16,
}

impl Granule {
    /// Bits of an address inside a page.
    pub(crate) const fn bits(self) -> u32 {
        match self {
            Granule::K4 => 12,
            Granule::K16 => 14,
        }
    }

    pub(crate) const fn page(self) -> u64 {
        1 << self.bits()
    }

    /// Bytes that one entry of a level stands for.
    pub(crate) const fn entry(self, level: u32) -> u64 {
        1 << (self.bits() + (3 - level) * (self.bits() - 3))
    }

    /// Bits of an address below a root: 39 or 47 at level 1, and 48 at level 0.
    pub(crate) const fn reach(self) -> u32 {
        if WIDE {
            return 48;
        }
        self.bits() + 3 * (self.bits() - 3)
    }

    /// TCR_EL1 for this granule in both halves: sizes, cached walks, 40 bits of physical address, 8 of ASID.
    pub(crate) const fn tcr(self) -> u64 {
        let size = 64 - self.reach() as u64;
        let (low, high) = match self {
            Granule::K4 => (0, 2),
            Granule::K16 => (2, 1),
        };
        let walks = 1 | 1 << 2 | 3 << 4;
        size | walks << 8 | low << 14 | size << 16 | walks << 24 | high << 30 | 2 << 32
    }
}

/// Zeroed memory: `pages` pages of 16 KiB, aligned to their whole size where that is a power of two, up to the 32 MiB of a block, and to 2 MiB
/// at most where it is none.
pub(crate) fn fresh(pages: u64) -> u64 {
    let len = pages << 14;
    let most = if len.is_power_of_two() { 32 } else { 2 };
    let align = len.next_power_of_two().min(most << 20);
    let at = (POOL + USED.load(SeqCst)).next_multiple_of(align);
    let end = RAM + bare::RAM_LEN;
    assert!(
        at + len <= end,
        "{pages} pages at {at:x} end behind the memory"
    );
    // The first vCPU alone takes memory.
    USED.store(at + len - POOL, SeqCst);
    // SAFETY: memory that nobody has yet.
    unsafe { reach::<u8>(at).write_bytes(0, len as usize) };
    at
}

/// Whether none of the places that the monitor may have is where the CPU has this address.
fn is_free(va: u64) -> bool {
    let at = match (WIDE, va >> 48) {
        (false, _) if va >> 47 == 0 => return true,
        (false, _) => va,
        // As docs/interfaces/wide-machines.md, section 8, has it.
        (true, 0) => va.wrapping_sub(1 << 47),
        (true, _) => va.wrapping_add((1 << 47) + (1 << 40)),
    };
    let slot = at >> 39 & 511;
    if WIDE {
        slot != WIDE_SLOT
    } else {
        !MONITOR_SLOTS.contains(&slot)
    }
}

/// One half's page tables. The root is at level 1, or at 0 if they have 48 bits of address.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Tables {
    pub(crate) granule: Granule,
    pub(crate) root: u64,
}

impl Tables {
    pub(crate) fn new(granule: Granule) -> Tables {
        Tables {
            granule,
            root: fresh(1),
        }
    }

    /// The place of an address's entry at `level`, with the tables above it, which are made where
    /// they are missing.
    pub(crate) fn place(&self, va: u64, level: u32) -> *mut u64 {
        assert!(is_free(va), "{va:#x} may be the monitor's");
        self.place_anywhere(va, level)
    }

    /// The same for an address where the monitor may be.
    pub(crate) fn place_anywhere(&self, va: u64, level: u32) -> *mut u64 {
        let mut table = self.root;
        for above in FIRST..level {
            let entry = self.index(table, va, above);
            // SAFETY: an entry of a table of ours.
            let next = unsafe { entry.read_volatile() };
            if next & TABLE == 0 {
                table = fresh(1);
                // SAFETY: as above.
                unsafe { entry.write_volatile(table | VALID | TABLE) };
            } else {
                table = next & 0xffff_ffff_f000;
            }
        }
        self.index(table, va, level)
    }

    fn index(&self, table: u64, va: u64, level: u32) -> *mut u64 {
        // No address has more bits, and a root may have two entries.
        let va = va & ((1 << self.granule.reach()) - 1);
        let index = va / self.granule.entry(level) % (self.granule.page() / 8);
        reach(table + index * 8)
    }

    /// Writes one entry, and waits until table walks see it.
    pub(crate) fn set(&self, va: u64, level: u32, entry: u64) {
        let place = self.place(va, level);
        // SAFETY: an entry of a table of ours. What the change means for running code is the
        // program's to know.
        unsafe { place.write_volatile(entry) };
        settle();
    }

    /// Maps a page or a block.
    pub(crate) fn map(&self, va: u64, level: u32, physical: u64, bits: u64) {
        let page = if level == 3 { TABLE } else { 0 };
        self.set(va, level, physical | bits | page);
    }
}

/// Waits until table walks see what was written.
pub(crate) fn settle() {
    // SAFETY: only waits.
    unsafe { asm!("dsb ish", "isb") };
}

/// Runs a TLB or cache instruction and waits for its end.
macro_rules! maintain {
    ($what:literal $(, $x:expr)?) => {
        // SAFETY: drops what the CPU remembers of memory or tables, which changes no contents.
        unsafe {
            core::arch::asm!("dsb ish", maintain!(@ $what $(, $x)?), "dsb ish", "isb",
                in("x0") { let x: u64 = 0 $(+ $x)?; x })
        }
    };
    (@ $what:literal) => { $what };
    (@ $what:literal, $x:expr) => { concat!($what, ", x0") };
}

/// What a vCPU needs to come to the high half. The low half has everything at its physical address
/// for that moment, and is empty afterwards.
struct Regime {
    tcr: AtomicU64,
    low: AtomicU64,
    high: AtomicU64,
    empty: AtomicU64,
}
static REGIME: Regime = Regime {
    tcr: AtomicU64::new(0),
    low: AtomicU64::new(0),
    high: AtomicU64::new(0),
    empty: AtomicU64::new(0),
};

/// An entry of the linker's table of addresses in the file's data.
#[repr(C)]
struct Address {
    at: u64,
    kind: u64,
    value: u64,
}
unsafe extern "C" {
    static __rela: Address;
    static __rela_end: Address;
}

/// Maps the memory and the devices, turns the MMU on, and calls `main` in the high half, with the low
/// half empty.
pub(crate) fn climb(granule: Granule, main: extern "C" fn()) -> ! {
    let (low, high) = (Tables::new(granule), Tables::new(granule));
    let block = granule.entry(2);
    let blocks = |from: u64, len: u64| (from..from + len).step_by(block as usize);
    let everything = blocks(RAM, bare::RAM_LEN).map(|at| (at, MEMORY)).chain(
        // The interrupt controller and the serial port.
        blocks(bare::GICD, 32 << 20)
            .chain(once(bare::SERIAL / block * block))
            .map(|at| (at, VALID | DEVICE | ACCESSED | PXN | UXN)),
    );
    for (at, bits) in everything {
        low.map(at, 2, at, bits);
        high.map(HIGH + at, 2, at, bits);
    }
    REGIME.low.store(low.root, SeqCst);
    REGIME.high.store(high.root, SeqCst);
    REGIME.empty.store(fresh(1), SeqCst);
    REGIME.tcr.store(granule.tcr(), SeqCst);
    turn_on();
    // Every address that the file holds as data becomes a high one. The code before the jump has the
    // low ones still, and reads none again.
    let (first, end) = (&raw const __rela, &raw const __rela_end);
    let count = (end as usize - first as usize) / size_of::<Address>();
    for n in 0..count {
        // SAFETY: inside the linker's table.
        let entry = unsafe { first.add(n) };
        // SAFETY: as above.
        let Address { at, value, .. } = unsafe { entry.read_volatile() };
        // SAFETY: the place of an address in this file's data, in memory of ours.
        unsafe { (at as *mut u64).write_volatile(HIGH + value) };
    }
    jump(
        arrive as *const () as u64,
        [high_address(main as *const () as u64), 0],
    )
}

/// Runs some code as a firmware does before it goes to a kernel: found by one block of 1 GiB, with pages of 4 KiB, where it is in
/// memory. The MMU is off before and behind that. So are the caches meanwhile, or what was written with them were not in memory then.
pub(crate) fn firmware() {
    let low = Tables::new(Granule::K4);
    low.map(RAM, 1, RAM, MEMORY);
    set!("mair_el1", MAIR);
    set!("tcr_el1", low.granule.tcr());
    set!("ttbr0_el1", low.root);
    set!("ttbr1_el1", fresh(1));
    maintain!("tlbi vmalle1");
    let before = read!("sctlr_el1");
    set!("sctlr_el1", before | 1);
    settle();
    set!("sctlr_el1", before);
    maintain!("tlbi vmalle1");
}

/// The high address of code or data of this file.
fn high_address(at: u64) -> u64 {
    HIGH + at - offset()
}

/// Goes on at the high address of `to`, on the same stack by its high address.
fn jump(to: u64, arguments: [u64; 2]) -> ! {
    // SAFETY: the high half has the same memory, and nothing comes back to this frame.
    unsafe {
        asm!("add sp, sp, {high}", "adrp x9, vectors", "add x9, x9, {high}", "msr vbar_el1, x9", "isb",
            "br {to}", high = in(reg) HIGH, to = in(reg) high_address(to), in("x0") arguments[0],
            in("x1") arguments[1], options(noreturn))
    }
}

extern "C" fn arrive(main: extern "C" fn()) -> ! {
    use_low(REGIME.empty.load(SeqCst));
    main();
    crate::psci::off()
}

/// Brings another vCPU to the high half if the first one is there, and does there what
/// [`programs`](crate::programs) has for it.
pub(crate) extern "C" fn other(number: usize, started: &Started) -> ! {
    if offset() == 0 && REGIME.tcr.load(SeqCst) != 0 {
        turn_on();
        let started = high_address(ptr::from_ref(started) as u64);
        jump(other as *const () as u64, [number as u64, started]);
    }
    if offset() != 0 {
        use_low(REGIME.empty.load(SeqCst));
    }
    crate::programs::other(number, started)
}

/// Has this vCPU use a root for the low half, with ASID 0, and forget all of the one before.
pub(crate) fn use_low(root: u64) {
    set!("ttbr0_el1", root);
    maintain!("tlbi vmalle1");
}

/// Turns the MMU and the caches on, with the regime's tables.
fn turn_on() {
    let [tcr, low, high] = [&REGIME.tcr, &REGIME.low, &REGIME.high].map(|r| r.load(SeqCst));
    set!("mair_el1", MAIR);
    set!("tcr_el1", tcr);
    set!("ttbr0_el1", low);
    set!("ttbr1_el1", high);
    maintain!("tlbi vmalle1");
    // M, C and I.
    set!("sctlr_el1", read!("sctlr_el1") | 1 | 1 << 2 | 1 << 12);
}
