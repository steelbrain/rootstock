//! A user closes a browser and opens it again, and goes to another app in between: once where the memory for translated code has room for all
//! of that (`reopened`), and once where it has been full since before (`reopened-full`). The program is the same, so what a part takes longer in the
//! second is what the full memory costs.
//!
//! The browser comes back in three ways: in the same memory at the same addresses, in the same memory at others, as a system moves programs,
//! and in other memory at the same addresses, as the system had thrown its files out of memory meanwhile.
//!
//! Behind each opening comes a loop that was hot before: its first round, and then many. Its 128 pages lead to each other by branches, calls and returns.
//! On a real chip it takes the same time each time. A machine that translates may have thrown the loop's code out, or the ways from one
//! page to the next, and has to come back to what it was.
use crate::cases::apps::{self, CALLS, FUNCTIONS, PAGES, call_all, code_at, page_of, sum_of};
use crate::cases::common::{DATA, END, PAGE, Program, RET, TEXT, branch, frame_of, run_el0, write};
use crate::cases::{Samples, now};
use crate::mmu::{Granule, climb, fresh, reach};

/// Apps that are there beside the browser: with it some 192,000 units, where `reopened-full` has room for 164,000.
const DESKTOP: usize = 14;
/// Openings in each way.
const TIMES: u64 = 8;
/// The browser begins at one of so many pages.
const PLACES: u64 = 1024;

/// Pages of the loop.
const LOOP: usize = 128;
const PIECES: usize = 8;
const WORDS: usize = 12;
/// Where a page has its function, in words.
const FUNCTION: usize = PIECES * WORDS;
const ROUNDS: u64 = 400;
const LOOP_AT: u64 = DATA / 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    Same,
    Moved,
    NewMemory,
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    let apps = apps::install::<DESKTOP>();
    let hot = hot_loop();
    let mut browser = Browser::new();
    sample_loop("the loop before", &hot);
    apps.iter().enumerate().for_each(call_all);
    browser.open();
    let mut chance = 1;
    for (way, names) in [
        (
            Way::Same,
            [
                "opened again",
                "an app behind it",
                "the loop's first round behind it",
                "the loop behind it",
            ],
        ),
        (
            Way::Moved,
            [
                "opened elsewhere",
                "an app behind that",
                "the loop's first round behind that",
                "the loop behind that",
            ],
        ),
        (
            Way::NewMemory,
            [
                "opened in new memory",
                "an app behind new memory",
                "the loop's first round behind new memory",
                "the loop behind new memory",
            ],
        ),
    ] {
        let [first, rest @ ..] = names;
        let mut opening = Samples::begin(first);
        let mut behind = rest.map(Samples::beside);
        for _ in 0..TIMES {
            browser.close(way);
            opening.leave_out();
            opening.add(browser.open(), FUNCTIONS);
            let number = by_chance(&mut chance);
            let since = now();
            call_all((number, &apps[number]));
            behind[0].add(now() - since, FUNCTIONS);
            hot.go();
            behind[1].add(rounds(1), LOOP as u64);
            behind[2].add(rounds(ROUNDS), ROUNDS * LOOP as u64);
        }
        opening.tell();
        behind.into_iter().for_each(Samples::tell);
    }
    sample_loop("the loop after all", &hot);
}

/// The loop by itself, with what the CPU counts in it: its time alone is too rough to tell one in a hundred.
fn sample_loop(name: &'static str, hot: &Program) {
    hot.go();
    rounds(ROUNDS);
    let mut samples = Samples::begin(name);
    (0..4 * TIMES).for_each(|_| samples.add(rounds(ROUNDS), ROUNDS * LOOP as u64));
    samples.tell();
}

/// The next app to go to. Three of four times it is one of four that are liked best.
fn by_chance(chance: &mut u64) -> usize {
    *chance = (chance.wrapping_mul(0x5851_f42d_4c95_7f2d)).wrapping_add(0x1405_7b7e_f767_814f);
    let one = (*chance >> 40) as usize;
    one / 4 % if one.is_multiple_of(4) { DESKTOP } else { 4 }
}

struct Browser {
    program: Program,
    asid: u64,
    frames: [u64; PAGES as usize],
    /// The page of its addresses at which it begins.
    first: u64,
    turn: u64,
}

impl Browser {
    /// Its functions are those behind the last app's.
    const NUMBER: u64 = DESKTOP as u64;

    fn new() -> Browser {
        let asid = Self::NUMBER + 1;
        let program = Program::new(asid);
        program.code(TEXT, frame_of(0, &CALLS));
        program.data(DATA, fresh(1));
        let mut browser = Browser {
            program,
            asid,
            frames: [0; PAGES as usize],
            first: 0,
            turn: 0,
        };
        browser.read_in();
        browser
    }

    /// Its files come into memory that nobody had.
    fn read_in(&mut self) {
        for (page, frame) in (0..).zip(&mut self.frames) {
            *frame = fresh(1);
            write(*frame, &page_of(Self::NUMBER * PAGES + page));
            // By address, as a system does it for a page that it has read: everything at once would put all other code to sleep too.
            for line in (*frame..*frame + PAGE).step_by(64) {
                maintain!("dc cvau", reach::<u8>(line) as u64);
            }
            for line in (*frame..*frame + PAGE).step_by(64) {
                maintain!("ic ivau", reach::<u8>(line) as u64);
            }
        }
    }

    fn va(&self, page: u64) -> u64 {
        code_at(DESKTOP) + (self.first + page) * PAGE
    }

    /// It ends, and will come back in this way.
    fn close(&mut self, way: Way) {
        for page in 0..PAGES {
            // SAFETY: an entry of its own tables, whose program doesn't run.
            unsafe { self.program.entry(self.va(page)).write_volatile(0) };
        }
        wait_for_stores();
        maintain!("tlbi aside1is", self.asid << 48);
        self.turn += 1;
        match way {
            Way::Same => {}
            Way::Moved => self.first = self.turn * 0x9e37_79b9 % PLACES,
            Way::NewMemory => self.read_in(),
        }
    }

    /// Begins, and runs each of its functions once. Gives the ticks.
    fn open(&self) -> u64 {
        let since = now();
        for (page, &frame) in (0..).zip(&self.frames) {
            self.program.code(self.va(page), frame);
        }
        wait_for_stores();
        self.program.go();
        let sum = run_el0(TEXT, self.va(0), self.va(PAGES));
        let took = now() - since;
        let first = Self::NUMBER * FUNCTIONS;
        check("the browser", sum, sum_of(first..first + FUNCTIONS));
        took
    }
}

/// A program that is a loop through 128 pages.
fn hot_loop() -> Program {
    let program = Program::new(Browser::NUMBER + 2);
    for page in 0..LOOP {
        let words = loop_page(page);
        program.code(LOOP_AT + page as u64 * PAGE, frame_of(0, &words));
    }
    program.data(DATA, fresh(1));
    program.go_first();
    program
}

/// A page of it: each piece reads a number, which is 0, and leaves the loop if it isn't, and the last one goes on to the next page. The first calls
/// another page's function. `x0` has the rounds that are left, and `x5` the sum.
fn loop_page(page: usize) -> [u32; FUNCTION + 8] {
    let to = |at: usize, page_to: usize, word: usize| {
        (page_to as i64 - page as i64) * PAGE as i64 + (word as i64 - at as i64) * 4
    };
    core::array::from_fn(|n| match (n / WORDS, n % WORDS) {
        (0, 3) => branch(true, to(n, (page + 7) % LOOP, FUNCTION)),
        (PIECES, 0) => 0x9100_04a5, // add x5, x5, #1
        (PIECES, 1) => RET,
        // Behind the last page's pieces: the end of a round.
        (PIECES, 2) => 0xd100_0400, // sub x0, x0, #1
        (PIECES, 3) => 0xb400_0040, // cbz x0, over the next
        (PIECES, 4) => branch(false, to(n, 0, 0)),
        (PIECES, 5) => 0xaa05_03e0, // mov x0, x5
        (PIECES, _) => END,
        (_, 0) => 0xf940_0022, // ldr x2, [x1]
        (_, 1) => 0xb400_0042, // cbz x2, over the next
        (_, 2) => END,
        (_, 11) if n + 1 < FUNCTION => branch(false, 4),
        (_, 11) if page + 1 < LOOP => branch(false, to(n, page + 1, 0)),
        (_, 11) => branch(false, to(n, page, FUNCTION + 2)),
        _ => 0x9100_04a5, // add x5, x5, #1
    })
}

/// So many rounds of the loop, whose program the vCPU is in. Gives the ticks.
fn rounds(count: u64) -> u64 {
    let since = now();
    let sum = run_el0(LOOP_AT, count, DATA);
    let took = now() - since;
    // One of the additions is the call, and the function has one.
    let of_page = PIECES * (WORDS - 4);
    check("the loop", sum, count * (LOOP * of_page) as u64);
    took
}

fn check(who: &str, sum: u64, right: u64) {
    if sum != right {
        say!("{who} came to {sum:#x} and not to {right:#x}");
        crate::psci::off();
    }
}

fn wait_for_stores() {
    // SAFETY: only waits for the stores to the tables.
    unsafe { core::arch::asm!("dsb ishst", "isb") };
}
