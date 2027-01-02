//! A shell runs one command after the other. For each its kernel names all addresses of the shell, as it begins a copy of it, and the shell waits. The command
//! has the same libraries at addresses of its own, runs some of their pages and ends. Then the shell goes on in all of its own. One shell does so, and
//! then four, each on a vCPU of its own, while another vCPU has nothing to do.
//!
//! On a real chip the shell finds its code in the caches. A machine that keeps translated code by its address, and puts away what no program seems to have any
//! more, may take the shell's too. And four shells at once all want what it keeps in common.
use core::array::from_fn;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use crate::cases::common::{
    END, Line, PAGE, Program, RUN, TEXT, branch, frame_of, run_el0, together,
};
use crate::cases::slept::sleep;
use crate::cases::{Samples, now};
use crate::gic::{self, VIRTUAL};
use crate::mmu::{Granule, climb, use_low};
use crate::psci::cpu_off;

const SHELLS: usize = 4;
/// The last one rests.
const CPUS: u64 = SHELLS as u64 + 1;
/// The shell's pages, and the ones that a command runs of them, every fifth.
const PAGES: usize = 300;
const EACH: usize = 5;
/// Pieces of a page, each of which goes on to the next by a branch.
const PIECES: usize = 8;
const WORDS: usize = 12;
/// Commands of a shell.
const TIMES: usize = 200;
/// Those that are in no sample.
const WARM: usize = 20;
/// A command begins at one of so many pages of its 32 MiB.
const PLACES: u64 = 1700;

static ENTRIES: [AtomicU64; PAGES] = [const { AtomicU64::new(0) }; PAGES];
/// What `TTBR0_EL1` gets for a program, and where its entries of the last level are.
struct Own {
    root: AtomicU64,
    table: AtomicU64,
}
/// Of each vCPU the shell, and its commands, one after the other.
static OWN: [[Own; 2]; SHELLS] = [const {
    [const {
        Own {
            root: AtomicU64::new(0),
            table: AtomicU64::new(0),
        }
    }; 2]
}; SHELLS];
/// The part that may begin, and how many vCPUs are through with theirs.
static BEGINS: Line = Line::new();
static THROUGH: Line = Line::new();

/// The page's code: each piece adds to a sum, and the last one goes on so many pages behind this one as x1 says by its lowest bit, or ends.
fn page(at: usize) -> [u32; PIECES * WORDS + 3] {
    const LAST: usize = PIECES * WORDS;
    let next = |step: usize, n: usize| {
        if at + step < PAGES {
            branch(false, step as i64 * PAGE as i64 - 4 * n as i64)
        } else {
            END
        }
    };
    from_fn(|n| match (n, n % WORDS) {
        (LAST, _) => 0x3600_0041, // tbz x1, #0, over the next
        _ if n == LAST + 1 => next(1, n),
        _ if n == LAST + 2 => next(EACH, n),
        (_, 0) => 0xd280_0003 | (at as u32) << 5, // movz x3, #at
        (_, 11) => branch(false, 4),
        _ => 0x9100_0400, // add x0, x0, #1
    })
}

impl Own {
    /// By the first vCPU, as it alone takes memory.
    fn get_ready(&self, asid: u64) {
        let program = Program::new(asid);
        program.code(TEXT, 0);
        self.table.store(program.entry(TEXT) as u64, SeqCst);
        self.root.store(program.root(), SeqCst);
        self.put(0, |_| 0);
    }

    /// Writes the entries of its pages, if it begins at that one.
    fn put(&self, first: u64, entry: impl Fn(usize) -> u64) {
        let table = self.table.load(SeqCst) as *mut u64;
        for at in 0..PAGES {
            // SAFETY: within the table, which has 2048 entries.
            let place = unsafe { table.add(first as usize + at) };
            // SAFETY: as above, and its program doesn't run.
            unsafe { place.write_volatile(entry(at)) };
        }
        // SAFETY: only waits for the stores to the tables.
        unsafe { core::arch::asm!("dsb ishst", "isb") };
    }

    fn begin(&self, first: u64) {
        self.put(first, |at| ENTRIES[at].load(SeqCst));
    }

    /// All of its addresses are named. Its pages may be there still.
    fn name(&self) {
        maintain!("tlbi aside1is", self.root.load(SeqCst));
    }

    /// Runs every page, or every fifth.
    fn run(&self, first: u64, all: bool) {
        set!("ttbr0_el1", self.root.load(SeqCst));
        let sum = run_el0(TEXT + first * PAGE, 0, all.into());
        let pages = if all { PAGES } else { PAGES / EACH };
        if sum != (pages * PIECES * (WORDS - 2)) as u64 {
            say!("the program went wrong: {sum}");
            crate::psci::off();
        }
    }
}
const _: () = assert!(PLACES + PAGES as u64 <= RUN / PAGE);

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

/// A shell and its commands. Gives the ticks that it takes the shell to go on, each time.
fn shell(cpu: usize, mut told: impl FnMut(usize, u64)) {
    let [shell, command] = &OWN[cpu];
    for time in 0..WARM + TIMES {
        shell.name();
        let first = (time as u64 * 0x9e37_79b9 + cpu as u64 * 400) % PLACES;
        command.begin(first);
        command.run(first, false);
        command.put(first, |_| 0);
        command.name();
        // The one without work has the time to look at what there is.
        let until = now() + read!("cntfrq_el0") / 2000;
        while now() < until {
            core::hint::spin_loop();
        }
        let since = now();
        shell.run(0, true);
        told(time, now() - since);
    }
}

extern "C" fn main() {
    gic::start();
    let program = Program::new(255);
    for (at, entry) in ENTRIES.iter().enumerate() {
        program.code(TEXT, frame_of(0, &page(at)));
        // SAFETY: the entry that was written just now.
        entry.store(unsafe { program.entry(TEXT).read_volatile() }, SeqCst);
    }
    for (n, own) in OWN.as_flattened().iter().enumerate() {
        own.get_ready(n as u64 + 1);
    }
    OWN.iter().for_each(|[shell, _]| shell.begin(0));
    use_low(OWN[0][0].root.load(SeqCst));
    together(CPUS);
    for (part, name) in [
        (1, "a shell goes on behind a command"),
        (2, "the same with four shells"),
    ] {
        BEGINS.set(part);
        let mut samples = None;
        shell(0, |time, ticks| {
            if time == WARM {
                samples = Some(Samples::begin(name));
            }
            if let Some(samples) = &mut samples {
                samples.add(ticks, PAGES as u64);
            }
        });
        if part == 2 {
            THROUGH.wait_for(|through| through == SHELLS as u64 - 1);
        }
        if let Some(samples) = samples {
            samples.tell();
        }
    }
    BEGINS.set(3);
}

pub(crate) fn other(cpu: usize) -> ! {
    if cpu == SHELLS {
        gic::join();
        gic::mark(gic::ENABLE, VIRTUAL);
        while BEGINS.get() < 3 {
            sleep(1);
        }
    } else {
        use_low(OWN[cpu][0].root.load(SeqCst));
        BEGINS.wait_for(|begins| begins >= 2);
        shell(cpu, |_, _| ());
        THROUGH.add(1);
    }
    cpu_off()
}
