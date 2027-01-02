//! Programs with and without memory where the monitor has what programs can read: a vCPU's registers. On a machine for kernels with 48 bits of
//! address each access asks whether it goes there (docs/interfaces/wide-machines.md, section 8).
//! 1. A program stores and loads there, by instructions of many kinds, and has no memory. Each has to have its fault.
//! 2. The program has the kernel map a page there, and loads from it as soon as it is told where that is. Then it tells its threads on the other
//!    vCPUs, which have run the same few loads all the time, from a page elsewhere. Each has to find what is in the page.
//!
//! The monitor for tests says where that is; on any other machine this has nothing to ask.
use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use crate::cases::common::{Line, together};
use crate::cases::window::window;
use crate::cpu::{Frame, SVC, enter, user};
use crate::mmu::{
    Granule, MEMORY, NOT_GLOBAL, PXN, READ_ONLY, TABLE, Tables, USER, UXN, WIDE, climb, fresh,
    physical, reach, settle, use_low,
};

const CPUS: usize = 4;
const PAGE: u64 = 4096;
const WORD: u64 = 0x5bd1_e995_0bad_cafe;
const CODE: u64 = 0x1_0000;
/// A page of the program's with what the threads tell each other, one line for each vCPU, and one that holds [`WORD`] all over.
const TOLD: u64 = 0x2_0000;
const ELSEWHERE: u64 = 0x3_0000;
const OF_A_PROGRAM: u64 = MEMORY | TABLE | USER | NOT_GLOBAL | PXN;
const DATA_ABORT: u64 = 0x24;
/// So many loads each thread does where it was before, at the least, and from the new page.
const BEFORE: u64 = 1 << 20;
const BEHIND: u64 = 1 << 16;
/// Places in the page, in bytes: some of the registers that a monitor keeps there.
const PLACES: [u64; 3] = [64, 256, 2048];

global_asm!(
    ".arch_extension lse",
    ".arch_extension simd",
    ".balign 64",
    ".global asks_program, asks_strays, asks_loads, asks_maps, asks_thread, asks_program_end",
    "asks_program:",
    "asks_strays:",
    "str x5, [x0]",
    "svc #0",
    "stp x5, x6, [x0, #16]",
    "svc #0",
    "str q0, [x0]",
    "svc #0",
    "st1 {{v0.16b, v1.16b}}, [x0]",
    "svc #0",
    "strb w5, [x0], #1",
    "svc #0",
    "stlr x5, [x0]",
    "svc #0",
    "ldadd x5, x6, [x0]",
    "svc #0",
    "ldsetal w5, w6, [x0]",
    "svc #0",
    "swp x5, x6, [x0]",
    "svc #0",
    "cas x5, x6, [x0]",
    "svc #0",
    "dc zva, x0",
    "svc #0",
    "asks_loads:",
    "ldr x3, [x0]",
    "svc #0",
    "ldp x3, x4, [x0]",
    "svc #0",
    "ldr q0, [x0]",
    "svc #0",
    "ldar x3, [x0]",
    "svc #0",
    // A call of the kernel's, which has the page's address in x0 behind it. Each place is loaded, and then the threads on other vCPUs are told of theirs, by
    // the addresses in x10 to x12 at the lines from x9 on.
    "asks_maps: svc #0",
    "ldr x5, [x0]",
    "ldr x6, [x0, #256]",
    "ldr x7, [x0, #2048]",
    "dmb ish",
    "str x10, [x9, #128]",
    "str x11, [x9, #256]",
    "str x12, [x9, #384]",
    "svc #0",
    // Loads from where x2 says, which are to be x4. How many are not is in x3. Whoever does it ends it behind x1 loads from another place than the
    // first, which is in x8. At x9 it says how many it has done there.
    "asks_thread: ldr x0, [x2]",
    "ldr x5, [x0]",
    "ldr x6, [x0, #256]",
    "ldr x7, [x0, #2048]",
    "cmp x5, x4",
    "ccmp x6, x4, #0, eq",
    "ccmp x7, x4, #0, eq",
    "cinc x3, x3, ne",
    "add x10, x10, #1",
    "str x10, [x9]",
    "cmp x0, x8",
    "b.eq asks_thread",
    "subs x1, x1, #1",
    "b.ne asks_thread",
    "svc #0",
    "asks_program_end:",
);
unsafe extern "C" {
    static asks_program: [u32; 0];
    static asks_strays: [u32; 0];
    static asks_loads: [u32; 0];
    static asks_maps: [u32; 0];
    static asks_thread: [u32; 0];
    static asks_program_end: [u32; 0];
}

static ROOT: AtomicU64 = AtomicU64::new(0);
/// Where each vCPU has its registers, and 1 if it can't say.
static WINDOWS: [Line; CPUS] = [const { Line::new() }; CPUS];
static WRONG: Line = Line::new();
static STOPPED: Line = Line::new();

/// Where a program has something of the code above.
fn of_program(code: *const [u32; 0]) -> u64 {
    CODE + (code as u64 - &raw const asks_program as u64)
}

pub(crate) fn run() -> ! {
    climb(Granule::K4, main)
}

extern "C" fn main() {
    if !WIDE {
        say!("not tried: this kernel has not 48 bits of address");
        return;
    }
    let low = Tables::new(Granule::K4);
    let pages = [fresh(1), fresh(1), fresh(1)];
    let [code, told, words] = pages;
    let from = physical(&raw const asks_program);
    for n in (0..&raw const asks_program_end as u64 - &raw const asks_program as u64).step_by(4) {
        // SAFETY: one of the words above.
        let word = unsafe { reach::<u32>(from + n).read_volatile() };
        // SAFETY: a page of ours.
        unsafe { reach::<u32>(code + n).write_volatile(word) };
        maintain!("dc cvau", reach::<u8>(code + n) as u64);
    }
    maintain!("ic ialluis");
    for at in (0..PAGE).step_by(8) {
        // SAFETY: a page of ours.
        unsafe { reach::<u64>(words + at).write_volatile(WORD) };
    }
    low.map(CODE, 3, code, MEMORY | USER | READ_ONLY | NOT_GLOBAL | PXN);
    low.map(TOLD, 3, told, MEMORY | USER | NOT_GLOBAL | PXN | UXN);
    low.map(ELSEWHERE, 3, words, MEMORY | USER | NOT_GLOBAL | PXN | UXN);
    for cpu in 0..CPUS as u64 {
        // SAFETY: a page of ours.
        unsafe { reach::<u64>(told + cpu * 128).write_volatile(ELSEWHERE) };
    }
    use_low(low.root);
    ROOT.store(low.root, SeqCst);
    let Some(own) = window(0) else {
        say!("nobody says where it is");
        return;
    };
    strays(own);
    together(CPUS as u64);
    let windows: [u64; CPUS] = core::array::from_fn(|cpu| match cpu {
        0 => own,
        _ => WINDOWS[cpu].wait_for(|at| at != 0),
    });
    for cpu in 1..CPUS as u64 {
        let done = reach::<u64>(told + cpu * 128 + 64);
        // SAFETY: a page of ours, where a thread says how far it is.
        while unsafe { done.read_volatile() } < BEFORE {
            core::hint::spin_loop();
        }
    }

    let mut frame = user(of_program(&raw const asks_maps), 0, PAGE);
    enter(&mut frame);
    for at in windows {
        let place = low.place_anywhere(at & !(PAGE - 1), 3);
        // SAFETY: an entry of a table of ours, for a page of the program's.
        unsafe { place.write_volatile(words | OF_A_PROGRAM | UXN) };
    }
    settle();
    (frame.x[0], frame.x[1]) = (own & !(PAGE - 1), PAGE);
    frame.x[9] = TOLD;
    for (x, at) in frame.x[10..].iter_mut().zip(&windows[1..]) {
        *x = at & !(PAGE - 1);
    }
    enter(&mut frame);
    if frame.class() != SVC {
        say!("esr {:08x} at address {:x}", frame.esr, frame.far);
    }
    let found = &frame.x[5..8];
    let wrong = found.iter().filter(|&&word| word != WORD).count();
    say!("memory there, as soon as the program has it: {wrong} of 3 words wrong, {found:x?}");
    STOPPED.wait_for(|stopped| stopped == CPUS as u64 - 1);
    say!(
        "what other vCPUs find there from then on: {} of {} times wrong",
        WRONG.get(),
        BEHIND * (CPUS as u64 - 1)
    );
}

/// A program stores and loads at the monitor's addresses, where it has nothing.
fn strays(own: u64) {
    let is_fault =
        |frame: &Frame, at: u64| frame.class() == DATA_ABORT && frame.far & !63 == at & !63;
    let [stores, loads, end] = [
        &raw const asks_strays,
        &raw const asks_loads,
        &raw const asks_maps,
    ]
    .map(of_program);
    set!("cpacr_el1", 3 << 20);
    let (mut no_fault, mut count) = (0, 0);
    for code in (stores..loads).step_by(8) {
        for place in PLACES {
            let mut frame = user(code, own + place, 0);
            enter(&mut frame);
            count += 1;
            no_fault += u64::from(!is_fault(&frame, own + place));
        }
    }
    say!(
        "stores to what isn't the program's: {no_fault} of {count} went wrong, as they had no fault"
    );
    let (mut no_fault, mut count) = (0, 0);
    for code in (loads..end).step_by(8) {
        for place in PLACES {
            let mut frame = user(code, own + place, 0);
            enter(&mut frame);
            count += 1;
            no_fault += u64::from(!is_fault(&frame, own + place));
        }
    }
    say!("loads from there: {no_fault} of {count} went wrong, as they had no fault");
}

pub(crate) fn other(number: usize) -> ! {
    use_low(ROOT.load(SeqCst));
    WINDOWS[number].set(window(number as u64).unwrap_or(1));
    let told = TOLD + number as u64 * 128;
    let mut frame = user(of_program(&raw const asks_thread), 0, BEHIND);
    (frame.x[2], frame.x[4]) = (told, WORD);
    (frame.x[8], frame.x[9]) = (ELSEWHERE, told + 64);
    enter(&mut frame);
    if frame.class() != SVC {
        say!("esr {:08x} at address {:x}", frame.esr, frame.far);
        WRONG.add(1);
    }
    WRONG.add(frame.x[3]);
    STOPPED.add(1);
    crate::psci::cpu_off()
}
