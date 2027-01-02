//! One of each event that leaves a program or a kernel's code: calls, faults, interrupts, TLBIs, another program's tables,
//! a device. The handlers do no more than they must, so that the event itself is what takes the time, and count.
use core::arch::{asm, global_asm};
use core::hint::{black_box, spin_loop};
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use super::{Samples, measure, now};
use crate::gic::{self, send};
use crate::mmu::{
    Granule, HIGH, MEMORY, NOT_GLOBAL, TABLE, Tables, USER, climb, fresh, reach, use_low,
};
use crate::start::{CPUS, number};

/// In the low half: EL0's code, a page of data, and one that isn't there.
const CODE: u64 = 0x10_0000_0000;
const DATA: u64 = CODE + (1 << 26);
const NOTHING: u64 = CODE + (2 << 26);
/// More than a machine will remember that an instruction faulted there.
const PLACES: usize = 640;
/// More than the second cache of any CPU that this is for.
const CACHES: u64 = 4 << 20;
/// The serial port's flags.
const FLAGS: u64 = bare::SERIAL + 0x18;

/// What each vCPU has taken, on cache lines of its own: interrupts, and calls and faults.
#[repr(C, align(128))]
struct Taken(AtomicU64, AtomicU64);
static TAKEN: [Taken; CPUS] = [const { Taken(AtomicU64::new(0), AtomicU64::new(0)) }; CPUS];
static ROOT: AtomicU64 = AtomicU64::new(0);
/// How many vCPUs run code that reads the page.
static READERS: AtomicU64 = AtomicU64::new(0);

global_asm!(
    ".balign 2048",
    ".globl event_vectors",
    "event_vectors:",
    ".irp offset, 0x000, 0x080, 0x100, 0x180, 0x200, 0x280, 0x300, 0x380, 0x400, 0x480",
    ".balign 128",
    // An interrupt, or else something of the instruction's own.
    ".if \\offset & 0x80",
    "b 3f",
    ".else",
    "b 2f",
    ".endif",
    ".endr",
    ".balign 2048",
    "2:",
    "stp x0, x1, [sp, #-16]!",
    "mrs x0, tpidr_el1",
    "ldr x1, [x0, #8]",
    "add x1, x1, #1",
    "str x1, [x0, #8]",
    "mrs x0, esr_el1",
    "lsr x0, x0, #26",
    "cmp x0, #0x15",
    "b.eq 4f",
    // A fault: on behind the load, or, if the address ends in 8, back to the load, which then has the address in x2.
    "mrs x1, far_el1",
    "tbnz x1, #3, 6f",
    "mrs x1, elr_el1",
    "add x1, x1, #4",
    "msr elr_el1, x1",
    "b 5f",
    "6:",
    "str x2, [sp, #8]",
    "b 5f",
    // A call. The last one goes back to who entered EL0.
    "4:",
    "cbz x8, 5f",
    "add sp, sp, #16",
    "br x28",
    "5:",
    "ldp x0, x1, [sp], #16",
    "eret",
    // An interrupt.
    "3:",
    "stp x0, x1, [sp, #-16]!",
    "mrs x0, s3_0_c12_c12_0",
    "msr s3_0_c12_c12_1, x0",
    "mrs x0, tpidr_el1",
    "ldr x1, [x0]",
    "add x1, x1, #1",
    "str x1, [x0]",
    "ldp x0, x1, [sp], #16",
    "eret",
    // EL0's code: x0 times, with the address x1.
    ".globl event_calls",
    "event_calls:",
    "1: svc #0",
    "subs x0, x0, #1",
    "b.ne 1b",
    "mov x8, #1",
    "svc #0",
    ".globl event_loads",
    "event_loads:",
    "1: ldr x9, [x1]",
    "subs x0, x0, #1",
    "b.ne 1b",
    "mov x8, #1",
    "svc #0",
    // The same once, in many places, each with the load in the middle.
    ".globl event_places",
    "event_places:",
    ".rept {places}",
    "mov x9, #0",
    "ldr x9, [x1]",
    "mov x8, #1",
    "svc #0",
    ".endr",
    ".globl event_end",
    "event_end:",
    places = const PLACES,
);

unsafe extern "C" {
    static event_vectors: [u32; 0];
    static event_calls: [u32; 0];
    static event_loads: [u32; 0];
    static event_places: [[u32; 4]; PLACES];
    static event_end: [u32; 0];
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

/// Takes exceptions and interrupts here, from now on.
fn join() {
    gic::join();
    set!("vbar_el1", &raw const event_vectors as u64);
    set!("tpidr_el1", ptr::from_ref(&TAKEN[number()]) as u64);
}

/// Runs EL0's code `times` times.
fn program(code: *const [u32; 0], times: u64, address: u64) {
    let at = CODE + (code as u64 - &raw const event_calls as u64);
    // SAFETY: the code changes these registers alone, and the handler comes back here with the stack as it is now.
    unsafe {
        asm!("msr elr_el1, {at}", "msr spsr_el1, xzr", "adr x28, 2f", "eret", "2:", at = in(reg) at,
            inout("x0") times => _, inout("x1") address => _, in("x2") DATA, out("x9") _, inout("x8") 0u64 => _, out("x28") _)
    };
}

extern "C" fn main() {
    gic::start();
    join();
    let low = Tables::new(Granule::K16);
    let (code, data) = (fresh(1), fresh(1));
    let len = &raw const event_end as usize - &raw const event_calls as usize;
    // SAFETY: a page of ours, longer than this code.
    unsafe { ptr::copy_nonoverlapping((&raw const event_calls).cast::<u8>(), reach(code), len) };
    for at in (0..len as u64).step_by(16) {
        let at = reach::<u8>(code + at);
        // SAFETY: cleans the page's lines for the instructions to come.
        unsafe { asm!("dc cvau, {}", in(reg) at) };
    }
    maintain!("ic ialluis");
    low.map(CODE, 3, code, MEMORY | USER);
    low.map(DATA, 3, data, MEMORY | USER);
    use_low(low.root);
    ROOT.store(low.root, SeqCst);

    // One more goes back out of EL0.
    traps("a call and back", 1_001, || {
        program(&raw const event_calls, 1_000, 0);
    });
    traps("a program's fault and back", 101, || {
        program(&raw const event_loads, 100, NOTHING);
    });
    traps("the kernel's fault and back", 100, || {
        (0..100).for_each(|_| load(NOTHING));
    });
    let memory = fresh(CACHES >> 14);
    cold(memory, "nothing, cold", || {});
    cold(memory, "a program's load and call, cold", || {
        program(&raw const event_loads, 1, DATA);
    });
    cold(memory, "a program's fault and call, cold", || {
        program(&raw const event_loads, 1, NOTHING);
    });
    // As most faults of a system: from some place that nobody remembers, and back to the same load.
    let mut n = 0;
    let mut elsewhere = || {
        n = (n + 1) % PLACES;
        // SAFETY: one of the places.
        let place = unsafe { (&raw const event_places).cast::<[u32; 4]>().add(n) };
        program(place.cast(), 1, NOTHING + 8);
    };
    (0..PLACES).for_each(|_| elsewhere());
    measure("a program's fault from a new place and call", 100, || {
        (0..100).for_each(|_| elsewhere());
    });
    cold(
        memory,
        "a program's fault from a new place and call, cold",
        elsewhere,
    );
    cold(memory, "the kernel's fault and back, cold", || {
        load(NOTHING)
    });

    // SAFETY: the handler keeps all registers.
    unsafe { asm!("msr daifclr, #3") };
    measure("an interrupt to itself, taken and ended", 20, || {
        interrupts(0)
    });
    cold(memory, "an interrupt to itself, cold", || interrupt(0));
    // SAFETY: a register of the serial port, whose read changes nothing.
    let flags = || unsafe { reach::<u32>(FLAGS).read_volatile() };
    measure("a read of a device", 10, || {
        (0..10).for_each(|_| _ = flags());
    });

    let other = Tables::new(Granule::K16);
    let of = |tables: &Tables, asid: u64| {
        tables.map(DATA + (1 << 14), 3, fresh(1), MEMORY | NOT_GLOBAL);
        tables.root | asid << 48
    };
    let roots = [of(&low, 1), of(&other, 2)];
    measure("other tables, and a load by them", 100, || {
        for n in 0..100 {
            set!("ttbr0_el1", roots[n % 2]);
            load(DATA + (1 << 14));
        }
    });
    use_low(low.root);

    // Far from any page that all programs have, as most of a program's own are.
    const OWN: u64 = CODE + (3 << 26);
    let frame = fresh(1);
    low.map(OWN, 3, frame, MEMORY | NOT_GLOBAL);
    let place = low.place(OWN, 3);
    set!("ttbr0_el1", low.root | 1 << 48);
    measure(
        "a program's own page: its TLBI and a load there",
        50,
        || {
            for n in 0..50 {
                // SAFETY: the entry of a page that is there all the time.
                unsafe {
                    place.write_volatile(frame | MEMORY | NOT_GLOBAL | TABLE | (n & 1) << 55)
                };
                maintain!("tlbi vale1is", OWN >> 12 | 1 << 48);
                load(OWN);
            }
        },
    );
    use_low(low.root);

    let place = low.place(DATA, 3);
    let entry = data | MEMORY | USER | TABLE;
    let changes = |name| {
        measure(name, 50, || {
            for n in 0..50 {
                // The software's bits, which change nothing.
                // SAFETY: the entry of a page that is there all the time.
                unsafe { place.write_volatile(entry | (n & 1) << 55) };
                maintain!("tlbi vale1is", DATA >> 12);
                load(DATA);
            }
        });
    };
    let with = |readers| {
        while READERS.load(SeqCst) < readers {
            spin_loop();
        }
    };
    changes("a page's TLBI and a load there, nobody else at it");
    crate::psci::start(1);
    with(1);
    changes("the same, 1 other at it");
    measure("an interrupt to another vCPU, until taken", 20, || {
        interrupts(1)
    });
    (2..4).for_each(crate::psci::start);
    with(3);
    changes("the same, 3 others at it");
}

/// A part whose `each` takes so many calls and faults.
fn traps(name: &'static str, times: u64, mut each: impl FnMut()) {
    let taken = &TAKEN[0].1;
    measure(name, times, || {
        let before = taken.load(SeqCst);
        each();
        assert!(taken.load(SeqCst) - before == times, "another number");
    });
}

/// 20 interrupts, each taken by the vCPU before the next.
fn interrupts(to: usize) {
    (0..20).for_each(|_| interrupt(to));
}

fn interrupt(to: usize) {
    let taken = &TAKEN[to].0;
    let before = taken.load(SeqCst);
    send(8, 1 << to);
    while taken.load(SeqCst) == before {
        spin_loop();
    }
}

/// `once`, for which all code and data come from the last cache or from memory, as for what a system does now and then. The time is
/// its alone, but the CPU counts what puts it out of the caches too: that is the part that does nothing.
fn cold(memory: u64, name: &'static str, mut once: impl FnMut()) {
    let mut each = || {
        for at in (memory..memory + CACHES).step_by(64) {
            // SAFETY: memory of ours.
            black_box(unsafe { reach::<u64>(at).read_volatile() });
        }
        let since = now();
        once();
        now() - since
    };
    each();
    let mut samples = Samples::begin(name);
    while !samples.is_full() {
        samples.add(each(), 1);
    }
    samples.tell();
}

fn load(at: u64) {
    // SAFETY: the page is there, or else the handler goes on behind the load.
    unsafe { asm!("ldr {}, [{at}]", out(reg) _, at = in(reg) at) };
}

pub(crate) fn other() -> ! {
    use_low(ROOT.load(SeqCst));
    join();
    // SAFETY: the handler keeps all registers.
    unsafe { asm!("msr daifclr, #3") };
    READERS.fetch_add(1, SeqCst);
    loop {
        load(DATA);
    }
}

const _: () = assert!(HIGH > NOTHING);
