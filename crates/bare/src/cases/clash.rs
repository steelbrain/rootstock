//! A program whose memory lies in a part of its half that x86 has at the same addresses as one where the kernel has pages, each a place where the
//! other has one too, as Go's heap does in some starts: it draws its place by chance. On two vCPUs: the first runs the program and the kernel by
//! turns, and the two of them move the program's pages meanwhile. Some are missing when the program comes to them, and then it is run at another place
//! before it goes on. The kernel reads and writes its own, and the program's by instructions with that one's rights. Each has to find its own memory,
//! and the page that the last `TLBI` has left. Then what an access costs the program there and where nobody else has anything, and a call of the kernel.
//!
//! Its half has 48 bits of address, so only a machine for such kernels can run it.
use core::arch::{asm, global_asm};
use core::hint::spin_loop;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use crate::cases::common::Cost;
use crate::cpu::{SVC, enter, user};
use crate::mmu::{
    Granule, HIGH, MEMORY, NOT_GLOBAL, PXN, READ_ONLY, TABLE, Tables, USER, UXN, VALID, WIDE,
    climb, fresh, physical, reach, settle, use_low,
};

const PART: u64 = 1 << 39;
/// Where Linux begins to map what it allocates, and the program's part that x86 has there too (docs/interfaces/wide-machines.md, section 8).
const KERNELS: u64 = HIGH.wrapping_add(256 * PART + OFFSET);
const PROGRAMS: u64 = 258 * PART + OFFSET;
/// A part that nobody else wants.
const ALONE: u64 = 20 * PART + OFFSET;
const OFFSET: u64 = 5 << 30;
const CODE: u64 = 0x1_0000;
const PAGE: u64 = 4096;
const PAGES: usize = 64;
const TURNS: u64 = 4000;
const OF_A_PROGRAM: u64 = MEMORY | TABLE | USER | NOT_GLOBAL | PXN;
/// The program's instruction that goes to the kernel.
const DATA_ABORT: u64 = 0x24;

global_asm!(
    ".balign 64",
    ".global clash_program, clash_program_end",
    // The sum in x3 of the first words of x1 pages from x0 on. Each is stored in its second one.
    "clash_program: ldr x5, [x0]",
    "str x5, [x0, #8]",
    "add x3, x3, x5",
    "add x0, x0, #1, lsl #12",
    "subs x1, x1, #1",
    "b.ne clash_program",
    "svc #0",
    "clash_program_end:",
);
unsafe extern "C" {
    static clash_program: [u32; 0];
    static clash_program_end: [u32; 0];
}

/// xorshift64.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }
}

/// What the other vCPU is to do: to write this into the entry at this address, for the page at that one. Each has a number.
static ENTRY: AtomicU64 = AtomicU64::new(0);
static VALUE: AtomicU64 = AtomicU64::new(0);
static PLACE: AtomicU64 = AtomicU64::new(0);
static ASKED: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn run() -> ! {
    climb(Granule::K4, main)
}

/// An entry goes, and then there is another one.
fn change(entry: u64, value: u64, va: u64) {
    for value in [0, value] {
        // SAFETY: an entry for a page of the program's.
        unsafe { (entry as *mut u64).write_volatile(value) };
        maintain!("tlbi vae1is", va >> 12);
    }
}

pub(crate) fn other() -> ! {
    for number in 1.. {
        while ASKED.load(SeqCst) < number {
            spin_loop();
        }
        let va = PLACE.load(SeqCst);
        if va == 0 {
            break;
        }
        change(ENTRY.load(SeqCst), VALUE.load(SeqCst), va);
        DONE.store(number, SeqCst);
    }
    crate::psci::cpu_off()
}

/// Has the other vCPU do it, and waits until it has.
fn ask(entry: u64, value: u64, va: u64) {
    ENTRY.store(entry, SeqCst);
    VALUE.store(value, SeqCst);
    PLACE.store(va, SeqCst);
    let number = ASKED.fetch_add(1, SeqCst) + 1;
    while va != 0 && DONE.load(SeqCst) < number {
        spin_loop();
    }
}

fn word(page: u64) -> *mut u64 {
    reach(page)
}

/// The program's memory in one part: two pages for each place, and which of them is there.
struct Memory {
    at: u64,
    entries: [u64; PAGES],
    pages: [[u64; 2]; PAGES],
    which: [usize; PAGES],
}

impl Memory {
    fn new(tables: &Tables, at: u64, random: &mut Random) -> Memory {
        let mut page = || {
            let page = fresh(1);
            random.below(2);
            // SAFETY: a page of ours.
            unsafe { word(page).write_volatile(random.0) };
            page
        };
        let pages = core::array::from_fn(|_| [page(), page()]);
        let entry = |n| tables.place(at + n as u64 * PAGE, 3) as u64;
        let memory = Memory {
            at,
            entries: core::array::from_fn(entry),
            pages,
            which: [0; PAGES],
        };
        for n in 0..PAGES {
            memory.write(n, memory.value(n));
        }
        settle();
        memory
    }

    fn page(&self, n: usize) -> u64 {
        self.pages[n][self.which[n]]
    }

    fn value(&self, n: usize) -> u64 {
        self.page(n) | OF_A_PROGRAM | UXN
    }

    fn write(&self, n: usize, value: u64) {
        // SAFETY: an entry for a page of the program's.
        unsafe { (self.entries[n] as *mut u64).write_volatile(value) };
    }

    fn place(&self, n: usize) -> u64 {
        self.at + n as u64 * PAGE
    }

    fn is_there(&self, n: usize) -> u64 {
        // SAFETY: a page of ours.
        unsafe { word(self.page(n)).read_volatile() }
    }

    /// Runs the program over the pages from `first` on. Pages that are `missing` come when it has come to them, behind a run at other ones. Whether it
    /// found what is there.
    fn runs(&self, first: usize, count: usize, missing: &mut [bool; PAGES]) -> bool {
        let mut frame = user(CODE, self.place(first), count as u64);
        loop {
            enter(&mut frame);
            if frame.class() == SVC {
                break;
            }
            let n = frame.far.wrapping_sub(self.at) / PAGE;
            let is_missing = frame.class() == DATA_ABORT
                && missing.get_mut(n as usize).is_some_and(core::mem::take);
            if !is_missing {
                say!("esr {:08x} at address {:x}", frame.esr, frame.far);
                return false;
            }
            self.write(n as usize, self.value(n as usize));
            settle();
            if first > 0 && !self.runs(0, 1, missing) {
                return false;
            }
        }
        let sum = (first..first + count).fold(0_u64, |sum, n| sum.wrapping_add(self.is_there(n)));
        let is_stored = |n: usize| {
            // SAFETY: a page of ours.
            let stored = unsafe { word(self.page(n) + 8).read_volatile() };
            stored == self.is_there(n)
        };
        frame.x[3] == sum && (first..first + count).all(is_stored)
    }

    /// What a page of the program's costs, on which it does two accesses. Before each run over all of them the kernel reads a word in `kernels` of its own.
    fn costs(&self, kernels: usize) -> Cost {
        const TIMES: u64 = 2000;
        Cost::of(TIMES * PAGES as u64, |_| {
            for _ in 0..TIMES {
                for n in 0..kernels as u64 {
                    // SAFETY: mapped for good.
                    unsafe { ((KERNELS + n * PAGE) as *const u64).read_volatile() };
                }
                let mut frame = user(CODE, self.at, PAGES as u64);
                enter(&mut frame);
            }
        })
    }
}

extern "C" fn main() {
    if !WIDE {
        say!("not tried: this kernel has not 48 bits of address");
        return;
    }
    crate::psci::start(1);
    let mut random = Random(0x0123_4567_89ab_cdef);
    let low = Tables::new(Granule::K4);
    let code = fresh(1);
    let from = physical(&raw const clash_program);
    let len = &raw const clash_program_end as u64 - &raw const clash_program as u64;
    for n in (0..len).step_by(4) {
        // SAFETY: one of the words above.
        let word = unsafe { reach::<u32>(from + n).read_volatile() };
        // SAFETY: a page of ours.
        unsafe { reach::<u32>(code + n).write_volatile(word) };
        maintain!("dc cvau", reach::<u8>(code + n) as u64);
    }
    maintain!("ic ialluis");
    low.map(CODE, 3, code, MEMORY | USER | READ_ONLY | NOT_GLOBAL | PXN);
    let mut memory = Memory::new(&low, PROGRAMS, &mut random);
    let alone = Memory::new(&low, ALONE, &mut random);

    let kernel = Tables {
        granule: Granule::K4,
        root: read!("ttbr1_el1") & 0xffff_ffff_f000,
    };
    let own: [u64; PAGES] = core::array::from_fn(|_| fresh(1));
    for (n, &page) in own.iter().enumerate() {
        kernel.map(
            KERNELS + n as u64 * PAGE,
            3,
            page,
            MEMORY | PXN | UXN | VALID,
        );
    }
    use_low(low.root);

    let (mut of_program, mut of_kernel, mut by_rights) = (0, 0, 0);
    let mut kept = [0_u64; PAGES];
    for turn in 1..=TURNS {
        let mut missing = [false; PAGES];
        for _ in 0..random.below(4) {
            let n = random.below(PAGES);
            memory.which[n] ^= 1;
            let (entry, va) = (memory.entries[n], memory.place(n));
            let value = if random.below(4) == 0 {
                missing[n] = true;
                0
            } else {
                missing[n] = false;
                memory.value(n)
            };
            if random.below(2) == 0 {
                change(entry, value, va);
            } else {
                ask(entry, value, va);
            }
        }
        for _ in 0..4 {
            let n = random.below(PAGES);
            let own = (KERNELS + n as u64 * PAGE) as *mut u64;
            // SAFETY: mapped for good, and nobody else writes there.
            of_kernel += u64::from(unsafe { own.read_volatile() } != kept[n]);
            // SAFETY: as above.
            unsafe { own.write_volatile(turn) };
            kept[n] = turn;
        }
        let first = random.below(PAGES);
        let count = 1 + random.below(PAGES - first);
        of_program += u64::from(!memory.runs(first, count, &mut missing));
        for _ in 0..2 {
            let n = random.below(PAGES);
            if missing[n] {
                continue;
            }
            let (its, own) = (memory.place(n), KERNELS + n as u64 * PAGE);
            let (found, between): (u64, u64);
            // SAFETY: both are mapped, and the program's second word is nobody's now.
            unsafe {
                asm!("ldtr {a}, [{its}]", "ldr {b}, [{own}]", "sttr {b}, [{its}, #8]",
                    its = in(reg) its, own = in(reg) own, a = out(reg) found, b = out(reg) between, options(nostack))
            };
            // SAFETY: a page of ours.
            let stored = unsafe { word(memory.page(n) + 8).read_volatile() };
            by_rights += u64::from(found != memory.is_there(n));
            by_rights += u64::from(between != kept[n] || stored != kept[n]);
        }
        for n in (0..PAGES).filter(|&n| missing[n]) {
            memory.write(n, memory.value(n));
        }
        settle();
    }
    ask(0, 0, 0);
    say!("a program where the kernel has pages: {of_program} of {TURNS} runs wrong");
    say!(
        "the kernel in between: {of_kernel} of {} words wrong",
        4 * TURNS
    );
    say!("the kernel with the program's rights: {by_rights} times wrong");

    // The same access each time, and the kernel has read at the same address of x86's in between. A CPU that made a fault of each would have the
    // monitor say that the program stands still. A Zen 4, a Zen 5 and a Xeon 6 walk once more by themselves.
    let again = (0..5000).filter(|_| {
        // SAFETY: mapped for good.
        unsafe { (KERNELS as *const u64).read_volatile() };
        !memory.runs(0, 1, &mut [false; PAGES])
    });
    say!(
        "a program behind the kernel each time: {} of 5000 runs wrong",
        again.count()
    );

    for kernels in [0, 1, 8, PAGES] {
        for (memory, place) in [(&memory, "there"), (&alone, "elsewhere")] {
            let cost = memory.costs(kernels);
            cost.say(format_args!(
                "a page of a program's {place}, beside {kernels} of the kernel's"
            ));
        }
    }
    // Where both have something these go by hand, each time: so the count says that this is such a place.
    for (memory, place) in [(&memory, "there"), (&alone, "elsewhere")] {
        let cost = Cost::of(1000, |_| {
            for _ in 0..1000 {
                // SAFETY: the program's page is mapped.
                unsafe {
                    asm!("ldtr {a}, [{its}]", its = in(reg) memory.at, a = out(reg) _, options(nostack, readonly));
                }
            }
        });
        cost.say(format_args!(
            "a word that the kernel reads with the program's rights {place}"
        ));
    }
}
