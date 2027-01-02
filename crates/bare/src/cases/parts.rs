//! A program that has a page at every address below 2^48, all of them the same 2 MiB of memory, and asks for the same word all over: once in
//! each 512 GiB, and once in each MiB where the monitor is. All these are addresses that a program may have, so each read has to give
//! what is there. Then the kernel does the same in its half. At the end of that, where x86 has no address and Linux has the window through which it
//! writes its page tables, there is other memory, and this says how long a store takes. At last the kernel reads its page at an address that shares
//! x86's with the first pages of programs, and a program reads those, by turns: there the machine may go on in its second layout.
//!
//! Its half has 48 bits of address, so only a machine for such kernels can run it.
use core::arch::asm;

use crate::cases::now;
use crate::cpu::{Frame, SVC, enter, hook, user};
use crate::mmu::{
    Granule, HIGH, MEMORY, PXN, READ_ONLY, TABLE, USER, UXN, VALID, WIDE, climb, fresh, reach,
    settle, use_low,
};

const WORD: u64 = 0x5bd1_e995_0bad_cafe;
const PART: u64 = 1 << 39;
const BLOCK: u64 = 1 << 21;
/// Where the code is in each block, behind the words.
const CODE_AT: u64 = 1 << 20;
/// Where the monitor is, as docs/interfaces/wide-machines.md, section 8, has it: this part of a program's addresses, and of the kernel's this one or the next, by
/// the layout.
const PROGRAMS: u64 = 300;
const KERNELS: u64 = 298;
/// Where Linux has the first pages of programs, and the kernel's part at the same addresses of x86's in the first layout.
const FIRST_PAGES: u64 = 341;
const ON_THEM: u64 = 339;
const LAST: u64 = 511;
/// How many words are stored in turn there.
const STORES: u64 = 1 << 15;
/// `ldr x5, [x0]`, `cmp x5, x4`, `cinc x3, x3, ne`, `add x0, x0, x2`, `subs x1, x1, #1`, `b.ne` to the first, `svc #0`
const READS: [u32; 7] = [
    0xf940_0005,
    0xeb04_00bf,
    0x9a83_0463,
    0x8b02_0000,
    0xf100_0421,
    0x54ff_ff61,
    0xd400_0001,
];
/// The same with `str x4, [x0]` before the first.
const WRITES: [u32; 8] = [
    0xf900_0004,
    0xf940_0005,
    0xeb04_00bf,
    0x9a83_0463,
    0x8b02_0000,
    0xf100_0421,
    0x54ff_ff41,
    0xd400_0001,
];

pub(crate) fn run() -> ! {
    climb(Granule::K4, main)
}

extern "C" fn main() {
    if !WIDE {
        say!("not tried: this kernel has not 48 bits of address");
        return;
    }
    let block = fresh(BLOCK >> 14);
    for at in (block..block + BLOCK).step_by(8) {
        // SAFETY: memory of ours.
        unsafe { reach::<u64>(at).write_volatile(WORD) };
    }
    let codes = [(CODE_AT, &READS[..]), (CODE_AT + 64, &WRITES[..])];
    for (at, code) in codes {
        for (n, word) in code.iter().enumerate() {
            // SAFETY: as above.
            unsafe { reach::<u32>(block + at + 4 * n as u64).write_volatile(*word) };
        }
    }
    maintain!("dc cvau", reach::<u8>(block + CODE_AT) as u64);
    maintain!("dc cvau", reach::<u8>(block + CODE_AT + 64) as u64);
    maintain!("ic ialluis");
    // Each table has 512 entries for the same.
    let table = |entry: u64| {
        let table = fresh(1);
        for n in 0..512 {
            // SAFETY: a table of ours.
            unsafe { reach::<u64>(table + 8 * n).write_volatile(entry) };
        }
        table
    };
    let second = table(block | MEMORY | USER | UXN);
    let first = table(second | VALID | TABLE);
    let root = table(first | VALID | TABLE);
    // The code by itself, in the first block, which is there for reading alone.
    let own = table(block | MEMORY | USER | UXN);
    // SAFETY: as above.
    unsafe { reach::<u64>(own).write_volatile(block | MEMORY | USER | READ_ONLY) };
    let above = table(own | VALID | TABLE);
    // SAFETY: as above.
    unsafe { reach::<u64>(root).write_volatile(above | VALID | TABLE) };
    settle();
    use_low(root);

    let ask = |code: u64, from: u64, count: u64, apart: u64| {
        let mut frame = user(code, from, count);
        frame.x[2] = apart;
        frame.x[4] = WORD;
        enter(&mut frame);
        if frame.class() != SVC {
            say!("esr {:08x} at address {:x}", frame.esr, frame.x[0]);
        }
        frame.x[3]
    };
    let wrong = ask(CODE_AT + 64, PART + BLOCK * 77 + 8, 511, PART);
    say!("one word written and read in each part but the first: {wrong} of 511 wrong");
    let words = PART >> 20;
    let wrong = ask(CODE_AT, PROGRAMS * PART + 0x3008, words, 1 << 20);
    say!("where the monitor is, a program: {wrong} of {words} words wrong");

    let second = table(block | MEMORY | PXN | UXN);
    let first = table(second | VALID | TABLE);
    let root = read!("ttbr1_el1") & 0xffff_ffff_f000;
    let start = HIGH + KERNELS * PART;
    for part in [KERNELS, KERNELS + 1, ON_THEM] {
        // SAFETY: the kernel's own root, which has nothing there.
        unsafe { reach::<u64>(root + 8 * part).write_volatile(first | VALID | TABLE) };
    }
    settle();
    let words = 2 * words;
    let reads = (0..words).map(|n| start + 0x3008 + (n << 20));
    // SAFETY: the memory that is there from here on, for reading alone.
    let wrong = reads.filter(|&at| unsafe { (at as *const u64).read_volatile() } != WORD);
    let wrong = wrong.count();
    say!("where the monitor is, the kernel: {wrong} of {words} words wrong");

    in_the_last_part(root, first);

    let (mut wrong, since) = (0, now());
    // Whoever starts the machine needs a moment to have it go on in the other layout.
    while now() - since < read!("cntfrq_el0") / 10 {
        for n in 0..16 {
            let at = HIGH + ON_THEM * PART + 0x3008 + (n << 20);
            // SAFETY: as above.
            wrong += u64::from(unsafe { (at as *const u64).read_volatile() } != WORD);
        }
        wrong += ask(CODE_AT, FIRST_PAGES * PART + 0x3008, 16, 1 << 20);
    }
    say!("where programs begin, the kernel and a program: {wrong} words wrong");
    behind_a_fault();
}

/// Where a load of the kernel's finds nothing, and its handler has it look elsewhere.
const NOTHING: u64 = HIGH.wrapping_add(220 * PART + 0x3008);

/// The kernel reads by a register, and by another one where nothing is. The handler gives both of them other addresses, the first one where the
/// monitor is, and the kernel goes on there.
fn behind_a_fault() {
    const THERE: u64 = HIGH.wrapping_add(ON_THEM * PART + 0x3008);
    fn elsewhere<const KERNELS: u64>(frame: &mut Frame) {
        assert!(frame.far == NOTHING, "another fault");
        frame.x[3] = THERE;
        frame.x[0] = HIGH.wrapping_add(KERNELS * PART + 0x3008);
    }
    let mut wrong = 0;
    for handler in [elsewhere::<KERNELS>, elsewhere::<{ KERNELS + 1 }>] {
        hook(Some(handler));
        for _ in 0..256 {
            let (a, b, c): (u64, u64, u64);
            // SAFETY: all of these words are mapped once the handler is done, and nobody writes them.
            unsafe {
                asm!("ldr {a}, [x0]", "ldr {b}, [x3]", "ldr {c}, [x0, #8]", a = out(reg) a, b = out(reg) b, c = out(reg) c,
                    inout("x0") THERE => _, inout("x3") NOTHING => _, options(nostack, readonly));
            }
            wrong += [a, b, c].iter().filter(|&&found| found != WORD).count();
        }
        hook(None);
    }
    say!("behind a fault, the kernel: {wrong} of 1536 words wrong");
}

/// Other memory than everywhere else, at the end of the kernel's half. `before` is a table with what the others have.
fn in_the_last_part(root: u64, before: u64) {
    const OTHER: u64 = !WORD;
    let block = fresh(BLOCK >> 14);
    for at in (block..block + BLOCK).step_by(8) {
        // SAFETY: memory of ours.
        unsafe { reach::<u64>(at).write_volatile(OTHER) };
    }
    let table = |entry: u64| {
        let table = fresh(1);
        for n in 0..512 {
            // SAFETY: a table of ours.
            unsafe { reach::<u64>(table + 8 * n).write_volatile(entry) };
        }
        table
    };
    let first = table(table(block | MEMORY | PXN | UXN) | VALID | TABLE);
    for (part, table) in [(LAST - 1, before), (LAST, first)] {
        // SAFETY: the kernel's own root, which has nothing there.
        unsafe { reach::<u64>(root + 8 * part).write_volatile(table | VALID | TABLE) };
    }
    settle();
    let last = HIGH.wrapping_add(LAST * PART);

    let mut wrong = 0;
    let mut is = |found: u64, right: u64| wrong += u64::from(found != right);
    for n in 0..4096 {
        // The same instructions for that part, for the one beside the monitor's, and for the kernel's first pages behind the monitor.
        let part = [LAST, LAST, KERNELS + 1, LAST - 1][n as usize % 4];
        let right = if part == LAST { OTHER } else { WORD };
        // Each block has the code from its middle on.
        let at = HIGH.wrapping_add(part * PART + n * BLOCK + 0x3008 + ((n * 40) & 0xffff));
        reads(at).into_iter().for_each(|found| is(found, right));
    }
    // From one part to the other by the offset alone, and where nothing but the instruction itself is at the end of all addresses.
    is(at_offset::<16>(last - 8), OTHER);
    is(at_offset::<-16>(last + 8), WORD);
    is(at_offset::<16>(last + 8), OTHER);
    is(at_offset::<-16>(0), OTHER);
    is(at_offset::<16>(0_u64.wrapping_sub(BLOCK)), OTHER);

    // As Linux does, a page at a time, and as it adds to a count.
    let mut least = u64::MAX;
    for turn in 1..=8 {
        let since = now();
        for page in 0..STORES / 512 {
            stores(last + page * 4096, turn);
        }
        least = least.min(now() - since);
        let written = (block..).step_by(8).take(STORES as usize);
        for (n, at) in written.enumerate() {
            // SAFETY: as above.
            is(
                unsafe { reach::<u64>(at).read_volatile() },
                turn + n as u64 % 512,
            );
        }
    }
    let counted = adds(last + 0x5000);
    is(counted[0], 8);
    // SAFETY: as above.
    is(
        unsafe { reach::<u64>(block + 0x5000).read_volatile() },
        8 + 3,
    );
    is(counted[1], 0);
    say!("where Linux writes its page tables: {wrong} words wrong");
    let apart = u128::from(least) * 1_000_000_000_000;
    let picoseconds = apart / u128::from(read!("cntfrq_el0") * STORES);
    say!("a store there: {picoseconds} ps");
}

/// What is at an address by loads of each kind, those that change their base too.
#[inline(never)]
fn reads(at: u64) -> [u64; 8] {
    let mut found = [0; 8];
    let mut base = at;
    // SAFETY: 32 bytes from there on are mapped, and nobody changes them.
    unsafe {
        asm!("ldr {a}, [{at}]", "ldp {b}, {c}, [{at}, #8]", "ldr {d}, [{at}, {n}, lsl #3]", "ldr {e}, [{base}], #8", "ldar {f}, [{base}]",
            "ldr {g}, [{base}, #8]!", "sub {base}, {base}, #16", "ldrsw {h}, [{base}]",
            at = in(reg) at, base = inout(reg) base, n = in(reg) 2_u64, a = out(reg) found[0], b = out(reg) found[1], c = out(reg) found[2],
            d = out(reg) found[3], e = out(reg) found[4], f = out(reg) found[5], g = out(reg) found[6], h = out(reg) found[7],
            options(nostack, readonly))
    };
    // Of the last one there is half, with its sign, and the base is back where it was.
    let half = found[0] as u32;
    if found[7] == i64::from(half.cast_signed()) as u64 && base == at {
        found[7] = found[0];
    }
    found
}

/// The word that lies so far from an address, by an instruction with that offset.
#[inline(never)]
fn at_offset<const BY: i64>(base: u64) -> u64 {
    let base = core::hint::black_box(base);
    let mut found = 0;
    for _ in 0..4 {
        // SAFETY: the word there is mapped.
        unsafe {
            asm!("ldur {found}, [{base}, #{by}]", found = out(reg) found, base = in(reg) base, by = const BY, options(nostack, readonly))
        };
    }
    found
}

/// Stores a number and those that follow in the 512 words of a page.
#[inline(never)]
fn stores(page: u64, from: u64) {
    // SAFETY: the page is mapped, and nobody else has it.
    unsafe {
        asm!(".balign 64", "2: str {v}, [{at}], #8", "add {v}, {v}, #1", "subs {n}, {n}, #1", "b.ne 2b",
            at = inout(reg) page => _, v = inout(reg) from => _, n = inout(reg) 512_u64 => _, options(nostack))
    };
}

/// Adds 3 to what is there by pairs of exclusives, each of 1. Returns what was there, and how many failed for good.
#[inline(never)]
fn adds(at: u64) -> [u64; 2] {
    let (mut first, mut failed) = (u64::MAX, 0);
    for _ in 0..3 {
        let (was, tries): (u64, u64);
        // SAFETY: the word is mapped, and nobody else has it.
        unsafe {
            asm!("mov {t}, #1000", ".balign 64", "2: ldxr {v}, [{at}]", "add {w}, {v}, #1", "stxr {f:w}, {w}, [{at}]", "cbz {f:w}, 3f",
                "subs {t}, {t}, #1", "b.ne 2b", "3:", at = in(reg) at, v = out(reg) was, w = out(reg) _, f = out(reg) _, t = out(reg) tries, options(nostack))
        };
        first = first.min(was);
        failed += u64::from(tries == 0);
    }
    [first, failed]
}
