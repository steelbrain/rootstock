//! Somebody opens programs that the machine had before its last start. Each wants a few functions of each of its pages, and that for the first
//! time: 1, 2 or 8 of 64, where macOS wants 1.5 as a browser is opened again.
//!
//! A machine that translates has kept what it made of them, on a disk. This asks what it costs to go there for a page: with `--file` the
//! host has nothing of the file in memory, and its disk takes 0.1 ms for each read. To make such a page's units anew takes less. Without
//! `--file` they are all made anew.
//!
//! On a real chip there is nothing to fetch. Each function changes the sum by a number of its own, so code that is not the right one shows too.
use crate::cases::apps::{FUNCTIONS, MOST, PAGES, code_at, install, sum_of};
use crate::cases::common::{END, PAGE, TEXT, frame_of, run_el0};
use crate::cases::{Samples, now};
use crate::mmu::{Granule, climb};

/// Programs for each part, as each is opened once.
const EACH: usize = MOST / 3;

/// Calls functions from `x0` to `x1`, `add` from each to the next. The sum comes back in `x0`.
const fn calls(add: u32) -> [u32; 8] {
    [
        0xaa00_03e2, // mov x2, x0
        0xd280_0000, // mov x0, #0
        0xd2c0_0403, // mov x3, #0x2000000000, which is DATA
        0xd63f_0040, // blr x2
        add,
        0xeb01_005f, // cmp x2, x1
        0x54ff_ffa3, // b.lo, to the blr
        END,
    ]
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    let apps = install::<MOST>();
    let parts = [
        ("one function of each page", 64, 0x9140_1042), // add x2, x2, #4, lsl #12
        ("two functions of each page", 32, 0x9140_0842), // add x2, x2, #2, lsl #12
        ("eight functions of each page", 8, 0x9120_0042), // add x2, x2, #2048
    ];
    for (part, (name, step, add)) in parts.into_iter().enumerate() {
        let calls = frame_of(0, &calls(add));
        let text = TEXT + PAGE * (1 + part as u64);
        let mut samples = Samples::begin(name);
        for (number, app) in apps.iter().enumerate().skip(part * EACH).take(EACH) {
            app.code(text, calls);
            app.go();
            let at = code_at(number);
            let since = now();
            let sum = run_el0(text, at, at + PAGES * PAGE);
            samples.add(now() - since, PAGES);
            let first = number as u64 * FUNCTIONS;
            let right = sum_of((first..first + FUNCTIONS).step_by(step));
            if sum != right {
                say!("app {number} came to {sum:#x} and not to {right:#x}");
                crate::psci::off();
            }
        }
        samples.tell();
    }
}
