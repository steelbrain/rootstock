//! A browser is closed and opened again: eight processes end, and eight others of the same 1,400 pages of code begin, in the same memory and each at
//! an address of its own. They come one behind the other on four vCPUs and stay. Once the machine has rested in between, as somebody does who opens a
//! browser, and once it has not.
//!
//! What a page leads to is as in a browser that was counted: some 17 places in other pages, all but one in pages that its process has come to before, as
//! code calls what others have called already. `begins` has the other kind, whose pages each lead on to one that nobody has come to yet. Of the calls of a
//! page each process does ten, others than the process before it, and it goes through all its pages five times.
//!
//! On a real chip the code is in the caches, and all that is new are the addresses. A machine that keeps translated code by its address has to move it.
use core::array::from_fn;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use crate::cases::common::{
    END, Line, PAGE, Program, RET, RUN, TEXT, branch, frame_of, run_el0, together,
};
use crate::cases::slept::sleep;
use crate::cases::{Samples, now};
use crate::gic::{self, VIRTUAL};
use crate::mmu::{Granule, climb, use_low};
use crate::psci::cpu_off;

const CPUS: usize = 4;
/// Of each vCPU.
const PROGRAMS: usize = 2;
const PAGES: usize = 1400;
/// Each begins at one of so many pages.
const PLACES: u64 = 3 * 2048;
/// A page's calls of other pages, and of those the ones that a process does.
const CALLS: usize = 16;
const DONE_CALLS: u32 = 10;
/// So often it goes through all of its pages: then some 60 ways out of them lead to the monitor for each page, as they did in that browser.
const AGAIN: usize = 5;
/// Instructions for each, and what they add to the sum.
const WORDS: usize = 6;
const ADDS: usize = WORDS - 2;
/// Functions that other pages call, behind the page's own code.
const FUNCTIONS: usize = 4;
const LEN: usize = 8;
const OWN: usize = CALLS * WORDS + 2;
/// Those that are in no sample.
const WARM: usize = 3;
const TIMES: usize = 12;
/// And the rest in front of each opening, in ms.
const PARTS: [(&str, u64); 2] = [("behind a rest", 400), ("at once", 0)];

/// What the entries of the pages say, and where the entries of the last level are that a process has, a table for each 32 MiB.
static ENTRIES: [AtomicU64; PAGES] = [const { AtomicU64::new(0) }; PAGES];
const TABLES: usize = (PLACES as usize + PAGES).div_ceil(2048);
struct Own {
    root: AtomicU64,
    tables: [AtomicU64; TABLES],
}
static OWN_BY: [[Own; PROGRAMS]; CPUS] = [const {
    [const {
        Own {
            root: AtomicU64::new(0),
            tables: [const { AtomicU64::new(0) }; TABLES],
        }
    }; PROGRAMS]
}; CPUS];
/// How often vCPUs have met.
static MET: Line = Line::new();

const fn mix(n: usize) -> usize {
    n.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 24
}

/// The page's code: its own, which calls functions of pages before it, each if a bit of x1 says so, and goes on to the next page; and then the
/// functions that others call.
fn page(at: usize) -> [u32; OWN + FUNCTIONS * LEN] {
    from_fn(|n| {
        let Some(n) = n.checked_sub(OWN) else {
            let call = n / WORDS;
            return match n % WORDS {
                _ if n == OWN - 2 => 0xd280_0003 | (at as u32) << 5, // movz x3, #at
                _ if n == OWN - 1 && at + 1 == PAGES => END,
                _ if n == OWN - 1 => branch(false, PAGE as i64 - 4 * n as i64),
                0 => 0x3600_0041 | (call as u32) << 19, // tbz x1, #call, over the next
                1 => {
                    let chance = mix(at * CALLS + call);
                    let (to, function) = (chance % at.max(1), chance / PAGES % FUNCTIONS);
                    let word = (OWN + function * LEN) as i64 - n as i64;
                    branch(true, (to as i64 - at as i64) * PAGE as i64 + 4 * word)
                }
                _ => 0x9100_0400, // add x0, x0, #1
            };
        };
        if n % LEN == LEN - 1 { RET } else { 0x9100_0400 }
    })
}

impl Own {
    /// By the first vCPU, as it alone takes memory.
    fn get_ready(&self, asid: u64) {
        let program = Program::new(asid);
        for (n, table) in self.tables.iter().enumerate() {
            let va = TEXT + n as u64 * RUN;
            program.code(va, 0);
            // SAFETY: an entry of its own tables, whose program doesn't run.
            unsafe { program.entry(va).write_volatile(0) };
            table.store(program.entry(va) as u64, SeqCst);
        }
        self.root.store(program.root(), SeqCst);
    }

    /// Writes the entry of one of its pages, if it begins at that one.
    fn put(&self, first: u64, at: usize, entry: u64) {
        let page = first as usize + at;
        let table = self.tables[page / 2048].load(SeqCst) as *mut u64;
        // SAFETY: within the table, which has 2048 entries.
        let place = unsafe { table.add(page % 2048) };
        // SAFETY: as above, and its program doesn't run.
        unsafe { place.write_volatile(entry) };
    }

    /// It begins there, with all of its pages.
    fn begin(&self, first: u64) {
        for (at, entry) in ENTRIES.iter().enumerate() {
            self.put(first, at, entry.load(SeqCst));
        }
        wait_for_stores();
    }

    fn end(&self, first: u64) {
        (0..PAGES).for_each(|at| self.put(first, at, 0));
        wait_for_stores();
        maintain!("tlbi aside1is", self.root.load(SeqCst));
    }

    /// Runs all its pages some times, with other calls than another turn.
    fn run(&self, first: u64, turn: usize) {
        set!("ttbr0_el1", self.root.load(SeqCst));
        let calls = ((1u32 << DONE_CALLS) - 1).rotate_left(5 * turn as u32 % 32);
        let calls = (calls | calls >> 16) & 0xffff;
        let sum = (0..AGAIN).fold(0, |sum, _| run_el0(TEXT + first * PAGE, sum, calls.into()));
        let each = CALLS * ADDS + calls.count_ones() as usize * (LEN - 1);
        if sum != (AGAIN * PAGES * each) as u64 {
            say!("the program went wrong: {sum} by {calls:#x}");
            crate::psci::off();
        }
    }
}

fn wait_for_stores() {
    // SAFETY: only waits for the stores to the tables.
    unsafe { core::arch::asm!("dsb ishst", "isb") };
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    gic::start();
    let program = Program::new(255);
    for (at, entry) in ENTRIES.iter().enumerate() {
        program.code(TEXT, frame_of(0, &page(at)));
        // SAFETY: the entry that was written just now.
        entry.store(unsafe { program.entry(TEXT).read_volatile() }, SeqCst);
    }
    for (n, own) in OWN_BY.as_flattened().iter().enumerate() {
        own.get_ready(n as u64 + 1);
    }
    together(CPUS as u64);
    let mut samples = None;
    openings(0, |part, time, ticks| {
        if time == WARM {
            samples = Some(Samples::begin(PARTS[part].0));
        }
        if let (Some(samples), Some(ticks)) = (&mut samples, ticks) {
            samples.add(ticks, (PROGRAMS * PAGES) as u64);
        }
        if time + 1 == WARM + TIMES
            && ticks.is_some()
            && let Some(samples) = samples.take()
        {
            samples.tell();
        }
    });
}

pub(crate) fn other(cpu: usize) -> ! {
    openings(cpu, |_, _, _| ());
    cpu_off()
}

/// One vCPU's part of all openings. Tells of each that it is about to begin, and how many ticks it took until all vCPUs were through.
fn openings(cpu: usize, mut tell: impl FnMut(usize, usize, Option<u64>)) {
    gic::join();
    gic::mark(gic::ENABLE, VIRTUAL);
    let own = &OWN_BY[cpu];
    use_low(own[0].root.load(SeqCst));
    let (mut met, mut turn) = (0, 0);
    let mut meet = || {
        met += CPUS as u64;
        MET.add(1);
        MET.wait_for(|all| all >= met);
    };
    for (part, &(_, rest)) in PARTS.iter().enumerate() {
        for time in 0..WARM + TIMES {
            turn += 1;
            let first = |n| (mix((turn * PROGRAMS + n) * CPUS + cpu) as u64 + 1) % PLACES;
            for (n, own) in own.iter().enumerate() {
                own.begin(first(n));
            }
            meet();
            if rest > 0 {
                sleep(rest);
            }
            tell(part, time, None);
            meet();
            let since = now();
            for (n, own) in own.iter().enumerate() {
                own.run(first(n), turn + n + cpu);
            }
            meet();
            tell(part, time, Some(now() - since));
            for (n, own) in own.iter().enumerate() {
                own.end(first(n));
            }
        }
    }
}
