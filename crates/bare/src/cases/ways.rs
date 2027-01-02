//! Code of a program that goes another way than before for the first time, at one conditional branch after the other: what the machine
//! does then that it doesn't do again. The code of both ways is made when the first of them runs.
use crate::cases::common::{END, Program, TEXT, frame_of, run_el0};
use crate::cases::{Samples, now};
use crate::mmu::{Granule, climb};

const PAGE: u64 = 1 << 14;
const PAGES: u64 = 512;
const BRANCHES: usize = 40;
/// Jumps behind the others, or goes on, by the lowest bit of x0. The first number is each page's own.
const EACH: [u32; 4] = [
    0x3600_0080, // tbz w0, #0, behind the last
    0x9100_0021, // add x1, x1, #number
    0xca00_0021, // eor x1, x1, x0
    0x9100_0c21, // add x1, x1, #3
];

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

extern "C" fn main() {
    let mut words = [END; EACH.len() * BRANCHES + 1];
    for each in words.as_chunks_mut().0 {
        *each = EACH;
    }
    let program = Program::new(1);
    let pages = || (0..PAGES).map(|n| TEXT + n * PAGE);
    for (number, page) in (0..).zip(pages()) {
        words[1] = EACH[1] | number << 10;
        program.code(page, frame_of(0, &words));
    }
    program.go_first();
    for page in pages().chain(pages()) {
        run_el0(page, 0, 0);
    }
    for name in [
        "another way for the first time",
        "the same way again",
        "and again",
    ] {
        let mut samples = Samples::begin(name);
        for page in pages() {
            let since = now();
            run_el0(page, 1, 0);
            samples.add(now() - since, BRANCHES as u64);
        }
        samples.tell();
    }
}
