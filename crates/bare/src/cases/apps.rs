//! A user goes from app to app, and each has its own code: 12,800 functions of 64 instructions in 200 pages. Two apps in
//! turn are what a machine that translates has room for with this case's memory. Fourteen are a quarter more than one has room
//! for, and twenty-four twice as many.
//!
//! Whoever translates keeps the code and notes about it, and has memory for both. The functions have as many branches as it takes for as
//! much of one as of the other, which is what macOS's code needs: 1.02 bytes of notes for one of code after its login.
//!
//! On a real chip it makes no difference. A machine that keeps translated code makes room once there is too much, and what went is
//! made again at the next visit. Each function changes the sum by a number of its own, so code that is not the right one shows too.
//!
//! [`day`] goes on among thirty for as long as it takes to make all the code that there is room for some three times, and tells what the
//! slowest hundredth of the pages and of the visits took: that is what a user feels. Another vCPU is busy with something else
//! meanwhile, but for the last part, in which both rest now and then.
use core::hint::spin_loop;

use crate::cases::common::{
    DATA, END, Line, PAGE, Program, RET, RUN, TEXT, frame_of, run_el0, together,
};
use crate::cases::slept::sleep;
use crate::cases::{Samples, now};
use crate::gic::{self, VIRTUAL};
use crate::mmu::{Granule, climb, fresh};

pub(crate) const MOST: usize = 24;
pub(crate) const A_DAY: usize = 30;
/// In each part of the day.
pub(crate) const VISITS: usize = 3 * A_DAY;
/// Between two of them, in milliseconds, where there is any.
const REST: u64 = 20;
const CPUS: u64 = 2;
/// The other vCPU rests too.
static RESTS: Line = Line::new();
/// Of an app.
pub(crate) const PAGES: u64 = 200;
/// Words of a function, and functions of a page.
const LEN: usize = 64;
/// Of a function, never taken.
const BRANCHES: usize = 13;
const EACH: usize = PAGE as usize / 4 / LEN;
pub(crate) const FUNCTIONS: u64 = PAGES * EACH as u64;
const ROUNDS: usize = 2;
/// Where the pages of an app's functions are.
pub(crate) const fn code_at(app: usize) -> u64 {
    TEXT + (app as u64 + 1) * RUN
}

/// Calls all functions from `x0` to `x1`. The sum comes back in `x0`.
pub(crate) const CALLS: [u32; 8] = [
    0xaa00_03e2, // mov x2, x0
    0xd280_0000, // mov x0, #0
    0xd2c0_0403, // mov x3, #0x2000000000, which is DATA
    0xd63f_0040, // blr x2
    0x9104_0042, // add x2, x2, #256
    0xeb01_005f, // cmp x2, x1
    0x54ff_ffa3, // b.lo, to the blr
    END,
];

/// Function `number` of all: branches to its end that are not taken, a store, and arithmetic.
fn function(number: u32) -> [u32; LEN] {
    let mut words = [RET; LEN];
    words[0] = 0x5280_0009 | (number & 0xffff) << 5; // mov w9, #number
    words[1] = 0x72a0_0009 | (number >> 16) << 5; // movk w9, #number >> 16, lsl #16
    words[2] = 0xcac0_1d20; // eor x0, x9, x0, ror #7
    for branch in 0..BRANCHES {
        let at = 3 + 3 * branch;
        let away = (LEN - 1 - (at + 1)) as u32;
        words[at] = 0xf940_006a | (branch as u32) << 10; // ldr x10, [x3, #8 * branch], which is 0
        words[at + 1] = 0xb500_000a | away << 5; // cbnz x10, the ret
        words[at + 2] = 0x8b0a_0000; // add x0, x0, x10
    }
    let rest = &mut words[3 + 3 * BRANCHES..LEN - 1];
    rest[0] = 0xf900_8060; // str x0, [x3, #256]
    rest[1] = 0x9100_052b; // add x11, x9, #1
    rest[2] = 0xca09_016d; // eor x13, x11, x9
    for (n, word) in rest[3..].iter_mut().enumerate() {
        *word = if n.is_multiple_of(2) {
            0x8b0b_01ad // add x13, x13, x11
        } else {
            0xca09_01ad // eor x13, x13, x9
        };
    }
    words
}

/// A page's functions, of all pages of all apps.
pub(crate) fn page_of(page: u64) -> [u32; EACH * LEN] {
    let first = page as usize * EACH;
    let mut words = [0; EACH * LEN];
    for (n, place) in words.as_chunks_mut::<LEN>().0.iter_mut().enumerate() {
        place.copy_from_slice(&function((first + n) as u32));
    }
    words
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

/// Installs so many apps, and has the vCPU go to the first.
pub(crate) fn install<const N: usize>() -> [Program; N] {
    let calls = frame_of(0, &CALLS);
    let data = fresh(1);
    let app = |number: usize| {
        let program = Program::new(number as u64 + 1);
        program.code(TEXT, calls);
        program.data(DATA, data);
        for page in 0..PAGES {
            let words = page_of(number as u64 * PAGES + page);
            program.code(code_at(number) + page * PAGE, frame_of(0, &words));
        }
        program
    };
    let apps: [Program; N] = core::array::from_fn(app);
    apps[0].go_first();
    apps
}

extern "C" fn main() {
    let apps = install::<MOST>();
    for (name, few) in [
        ("two apps in turn", 2),
        ("fourteen apps in turn", 14),
        ("twenty-four apps in turn", MOST),
    ] {
        apps[..few].iter().enumerate().for_each(call_all);
        let mut samples = Samples::begin(name);
        for _ in 0..ROUNDS {
            for one in apps[..few].iter().enumerate() {
                let since = now();
                call_all(one);
                samples.add(now() - since, FUNCTIONS);
            }
        }
        samples.tell();
    }
    // And now one of them for good.
    for name in [
        "one again",
        "one again, twice",
        "one again, three times",
        "one again, four times",
    ] {
        let mut samples = Samples::begin(name);
        let since = now();
        call_all((MOST / 2, &apps[MOST / 2]));
        samples.add(now() - since, FUNCTIONS);
        samples.tell();
    }
}

/// Calls each function of an app once.
pub(crate) fn call_all((number, app): (usize, &Program)) {
    app.go();
    call(number, 0, PAGES);
}

/// Calls the functions of some of the pages of the app that the vCPU is in, and says how long that took.
fn call(number: usize, first: u64, pages: u64) -> u64 {
    let at = code_at(number) + first * PAGE;
    let since = now();
    let sum = run_el0(TEXT, at, at + pages * PAGE);
    let took = now() - since;
    let first = number as u64 * FUNCTIONS + first * EACH as u64;
    let right = sum_of(first..first + pages * EACH as u64);
    if sum != right {
        say!("app {number} came to {sum:#x} and not to {right:#x}");
        crate::psci::off();
    }
    took
}

/// What the functions of these numbers come to, called one after the other.
pub(crate) fn sum_of(functions: impl Iterator<Item = u64>) -> u64 {
    functions.fold(0, |sum, number| number ^ sum.rotate_right(7))
}

pub(crate) fn day() -> ! {
    climb(Granule::K16, a_day)
}

/// The timer's interrupt can wake this vCPU from now on.
pub(crate) fn can_sleep() {
    gic::join();
    gic::mark(gic::ENABLE, VIRTUAL);
}

pub(crate) fn other() -> ! {
    can_sleep();
    loop {
        if RESTS.get() == 0 {
            spin_loop();
        } else {
            sleep(1);
        }
    }
}

extern "C" fn a_day() {
    gic::start();
    can_sleep();
    together(CPUS);
    let apps = install::<A_DAY>();
    apps.iter().enumerate().for_each(call_all);
    let mut last = 0;
    let mut in_turn = || {
        last = (last + 1) % A_DAY;
        last
    };
    let mut by_chance = by_chance(1);
    let ways: [(_, &mut dyn FnMut() -> usize, _); 3] = [
        ("thirty apps in turn", &mut in_turn, false),
        ("thirty apps by chance", &mut by_chance.clone(), false),
        ("thirty apps, with rests", &mut by_chance, true),
    ];
    for (name, next, rests) in ways {
        RESTS.set(rests.into());
        let (mut by_page, mut by_visit) = (Spread::new(), Spread::new());
        let mut samples = Samples::begin(name);
        for _ in 0..VISITS {
            let number = next();
            if rests {
                sleep(REST);
            }
            apps[number].go();
            let mut visit = 0;
            for page in 0..PAGES {
                let took = call(number, page, 1);
                by_page.add(took);
                visit += took;
            }
            by_visit.add(visit);
            samples.add(visit, FUNCTIONS);
        }
        samples.tell();
        by_page.tell(name, "a page");
        by_visit.tell(name, "a visit");
    }
}

/// The next app to go to. Half of the times it is one of four that are liked best.
pub(crate) fn by_chance(mut chance: u64) -> impl FnMut() -> usize + Clone {
    move || {
        chance = (chance.wrapping_mul(0x5851_f42d_4c95_7f2d)).wrapping_add(0x1405_7b7e_f767_814f);
        let one = (chance >> 40) as usize;
        one / 2 % if one.is_multiple_of(2) { 4 } else { A_DAY }
    }
}

/// How long many things took, in steps of a 32nd.
pub(crate) struct Spread {
    counts: [u32; STEPS * 48],
    all: u32,
}

const STEPS: usize = 32;

impl Spread {
    pub(crate) const fn new() -> Spread {
        Spread {
            counts: [0; STEPS * 48],
            all: 0,
        }
    }

    /// Ticks of the counter.
    pub(crate) fn add(&mut self, ticks: u64) {
        let ns = u128::from(ticks) * 1_000_000_000 / u128::from(read!("cntfrq_el0"));
        // Between one power of two and the next there are so many steps.
        let ns = (ns as u64).max(STEPS as u64);
        let power = ns.ilog2() - STEPS.ilog2();
        let at = power as usize * STEPS + (ns >> power) as usize - STEPS;
        self.counts[at.min(STEPS * 48 - 1)] += 1;
        self.all += 1;
    }

    /// What all but so many of a thousand took at most.
    pub(crate) fn but(&self, slower: u32) -> u64 {
        let enough = self.all - self.all * slower / 1000;
        let mut seen = 0;
        let at = self.counts.iter().position(|count| {
            seen += count;
            seen >= enough
        });
        let at = at.unwrap_or(0);
        ((at % STEPS + STEPS + 1) as u64) << (at / STEPS)
    }

    pub(crate) fn tell(&self, name: &str, what: &str) {
        for (which, slower) in [
            ("the middle one", 500),
            ("all but a hundredth", 10),
            ("the slowest", 0),
        ] {
            say!("{name}: {what}, {which}: {} ns", self.but(slower));
        }
    }
}
