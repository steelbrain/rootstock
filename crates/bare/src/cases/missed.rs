//! 60 programs take turns, each with pages of libraries that all share by global pages. Meanwhile the kernel gives some of these pages other
//! memory, each time with a `TLBI` for the program that ran last. To a real chip each is done with at once. A machine that keeps tables of its own for
//! each program has to take the page from all that have it, by the time that they run again: what it costs to come back to a program that has missed
//! so many of these, and mostly has no such page. macOS's had missed 12 of them on average.
//!
//! The pages have numbers, and the one that a page gets is another one: so a program that still has the old page is found.
use crate::cases::{Samples, now};
use crate::cpu::{enter, user};
use crate::mmu::{
    Granule, MEMORY, PXN, READ_ONLY, TABLE, Tables, USER, UXN, VALID, climb, fresh, reach, settle,
    use_low,
};
use crate::psci::off;

const PROGRAMS: usize = 60;
const PAGE: u64 = 1 << 14;
/// What a table of the last level is for, and its entries.
const PART: u64 = 1 << 25;
const ENTRIES: u64 = 2048;
/// The libraries, a table each.
const PARTS: u64 = 120;
/// A program's pages lie by four in 2 MiB, as macOS's do, or all programs' tables are more than a machine keeps. Some of these pieces all programs
/// have, and some are of its own choice.
const PIECE: u64 = 128;
const ALL: usize = 12;
const PIECES: usize = 60;
const PAGES: usize = 4 * PIECES;
const FRAMES: u64 = 1024;
/// More than the second level of any CPU's caches has.
const OTHER_DATA: u64 = 8 << 20;
/// Before one that counts, so many others.
const EACH: usize = 7;
const TIMES: usize = 200;

const LOW: u64 = 0x10_0000_0000;
/// Behind them the code, and the list of each program's pages.
const COMMON: u64 = LOW + PARTS * PART;

const BITS: u64 = MEMORY | USER | READ_ONLY | PXN | TABLE;

struct Random(u64);
impl Random {
    fn below(&mut self, most: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % most
    }
}

/// Adds up in x4 what the pages between x0 and x1 on the list begin with.
fn code() -> u64 {
    el0_code!(
        "5:",
        "ldr x6, [x0], #8",
        "ldr x7, [x6]",
        "add x4, x4, x7",
        "cmp x0, x1",
        "b.lo 5b"
    )
}

struct Programs {
    roots: [u64; PROGRAMS],
    /// Where the tables of the libraries are, one behind the other.
    tables: u64,
    lists: u64,
    frames: u64,
    other_data: u64,
    random: Random,
}

impl Programs {
    fn make() -> Programs {
        let other_data = fresh(OTHER_DATA / PAGE);
        let frames = fresh(FRAMES);
        let tables = fresh(PARTS);
        let lists = fresh(PROGRAMS as u64);
        let common = fresh(1);
        let code_page = fresh(1);
        // SAFETY: the code lies in this file, and is not as long as that.
        unsafe { reach::<u8>(code_page).copy_from_nonoverlapping(code() as *const u8, 64) };
        maintain!("ic ialluis");
        // SAFETY: pages of ours, which nothing uses yet.
        let put = |at: u64, word: u64| unsafe { reach::<u64>(at).write_volatile(word) };
        let mut random = Random(0x2545_f491_4f6c_dd1d);
        for n in 0..FRAMES {
            put(frames + n * PAGE, n + 1);
        }
        for n in 0..PARTS * ENTRIES {
            put(
                tables + n * 8,
                (frames + random.below(FRAMES) * PAGE) | BITS | UXN,
            );
        }
        put(common, code_page | BITS);
        for n in 0..PROGRAMS as u64 {
            put(common + 8 + n * 8, (lists + n * PAGE) | BITS | UXN);
        }
        let mut piece = || {
            let first = random.below(PARTS * ENTRIES / PIECE) * PIECE;
            [0; 4].map(|_| LOW + (first + random.below(PIECE)) * PAGE)
        };
        let of_all = [0; ALL].map(|_| piece());
        let roots = core::array::from_fn(|program| {
            let space = Tables::new(Granule::K16);
            for part in 0..PARTS {
                space.set(LOW + part * PART, 2, (tables + part * PAGE) | VALID | TABLE);
            }
            space.set(COMMON, 2, common | VALID | TABLE);
            let mut list = [[0; 4]; PIECES];
            for (n, pages) in list.iter_mut().enumerate() {
                *pages = of_all.get(n).copied().unwrap_or_else(&mut piece);
            }
            for (n, page) in list.as_flattened().iter().enumerate() {
                put(lists + program as u64 * PAGE + n as u64 * 8, *page);
            }
            space.root
        });
        Programs {
            roots,
            tables,
            lists,
            frames,
            other_data,
            random,
        }
    }

    /// Page `n` of a program.
    fn page(&self, program: usize, n: usize) -> u64 {
        // SAFETY: a list of ours.
        unsafe { reach::<u64>(self.lists + program as u64 * PAGE + n as u64 * 8).read() }
    }

    fn entry(&self, page: u64) -> *mut u64 {
        reach(self.tables + (page - LOW) / PAGE * 8)
    }

    /// Another program runs, on its first `count` pages.
    fn go(&self, program: usize, count: usize) -> u64 {
        let list = COMMON + PAGE + program as u64 * PAGE;
        let mut frame = user(COMMON, list, list + count as u64 * 8);
        set!(
            "ttbr0_el1",
            self.roots[program] | (program as u64 + 1) << 48
        );
        enter(&mut frame);
        frame.x[4]
    }

    /// One of a program's pages is other memory from now on.
    fn change(&mut self, program: usize) {
        let n = self.random.below(PAGES as u64) as usize;
        let (page, frame) = (self.page(program, n), self.random.below(FRAMES));
        let entry = self.entry(page);
        // SAFETY: an entry of a table of ours, and no program runs.
        unsafe { entry.write_volatile(0) };
        settle();
        maintain!("tlbi vale1is", (program as u64 + 1) << 48 | page >> 12);
        // SAFETY: as above.
        unsafe { entry.write_volatile((self.frames + frame * PAGE) | BITS | UXN) };
        settle();
    }

    /// All of a program's pages, each of which has to be the one that it is now.
    fn check(&self, program: usize) {
        let number = |n| {
            // SAFETY: a table of ours.
            let entry = unsafe { self.entry(self.page(program, n)).read_volatile() };
            ((entry & 0xffff_ffff_c000) - self.frames) / PAGE + 1
        };
        let sum: u64 = (0..PAGES).map(number).sum();
        assert!(
            self.go(program, PAGES) == sum,
            "program {program} has a page that is another one's now"
        );
    }

    /// What other programs and the kernel do meanwhile, so that what the machine needs next is in no near cache.
    fn read(&self) {
        for at in (self.other_data..self.other_data + OTHER_DATA).step_by(64) {
            // SAFETY: memory of ours.
            unsafe { reach::<u64>(at).read_volatile() };
        }
    }
}

/// `changes`: so many at each of `of` changes of program. `pages`: how many of its pages the program goes over, which count too.
fn part(name: &'static str, programs: &mut Programs, (changes, of): (usize, usize), pages: usize) {
    let mut step = 0;
    let mut next = |programs: &mut Programs| {
        let program = step % PROGRAMS;
        step += 1;
        if step % of == 0 {
            (0..changes).for_each(|_| programs.change((program + PROGRAMS - 1) % PROGRAMS));
        }
        program
    };
    for _ in 0..2 * PROGRAMS {
        let program = next(programs);
        programs.check(program);
    }
    let mut samples = Samples::begin(name);
    for n in 0..TIMES * EACH {
        let program = next(programs);
        if n % EACH == 0 {
            programs.read();
            let since = now();
            programs.go(program, pages);
            samples.add(now() - since, 1);
        }
        programs.check(program);
    }
    samples.tell();
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    // 16 bits of ASID, and nothing in the low half.
    set!("tcr_el1", read!("tcr_el1") | 1 << 36);
    use_low(read!("ttbr0_el1") & 0xffff_ffff_f000);
    let mut programs = Programs::make();
    let all = &mut programs;
    part("to come to a program, no TLBI meanwhile", all, (0, 1), 1);
    part("to come to a program behind 12 TLBIs", all, (1, 5), 1);
    part("to come to a program behind 120 TLBIs", all, (2, 1), 1);
    part("to come to a program behind 480 TLBIs", all, (8, 1), 1);
    part(
        "a program and its pages, no TLBI meanwhile",
        all,
        (0, 1),
        PAGES,
    );
    part(
        "a program and its pages behind 480 TLBIs",
        all,
        (8, 1),
        PAGES,
    );
    part(
        "a program and its pages behind 1,500 TLBIs",
        all,
        (25, 1),
        PAGES,
    );
    off()
}
