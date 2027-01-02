//! Messages sent to objects, as Objective-C sends them: a look in a cache for the method, and a jump to it.
//!
//! A turn sends to the next of 256 objects of three classes. That method sends twice more, and counts a reference up and
//! down. All three sends jump by one `br`, so only who has sent tells where it goes. That is much code for little work, in a
//! chain that is always the same: what a translator gains that looks at more than one piece of code at once.
//!
//! The code lies in one page, or who sends in one and the library in the next. Then two programs have the same page of who
//! sends, with another library behind it at the same address, and take turns. The libraries' numbers differ, so a turn in
//! the wrong one shows in the sum.
//!
//! Each is timed twice: when it has run for a while, and after the vCPU has slept now and then, which a monitor may use
//! for work on what runs most.
use core::arch::{asm, global_asm};
use core::array::from_fn;

use super::common::{DATA, PAGE, Program, TEXT};
use super::{Samples, now};
use crate::cpu::{DONE, SVC, enter, user};
use crate::gic::{self, NONE, VIRTUAL, acknowledge, end};
use crate::mmu::{Granule, climb, fresh, reach};

const OBJECTS: u64 = 256;
/// Class, count, two numbers, and the next object.
const OBJECT: u64 = 40;
/// Classes lie behind the objects, and the stack at the page's end. Each is a mask and 16 pairs of a name and a method.
const CLASSES: u64 = 12 << 10;
const CLASS: u64 = 8 * 33;
/// The names. The first two have the same place, so one of them is found at the second look.
const VALUE: u64 = 0x1008;
const TURN: u64 = 0x101a;
const NEXT: u64 = 0x1023;
/// Where methods are: one in the page of who sends, the others so far behind the library's start and 16 bytes apart.
const SENDER: u64 = 128;
const METHODS: u64 = 224;
/// The library's place in the same page, and all that it takes.
const NEAR: u64 = 1024;
const LIBRARY: u64 = METHODS + 4 * 16;

/// How often a sample goes round all objects, and how often before the other program has its turn.
const ROUNDS: u64 = 64;
const GO: u64 = 4;
/// It runs for so many milliseconds before it is timed. Then it sleeps so often for so many, and runs for some between them.
const RUNS: u64 = 1_200;
const SLEEPS: u64 = 200;
const SLEEP: u64 = 5;

global_asm!(
    ".arch_extension lse",
    ".macro send_code name, gap, mix",
    ".balign 4",
    ".global \\name",
    // x0: the objects; x1: how many rounds. The sum of what all methods gave is in x0 in the end.
    "\\name:",
    "mov x19, #0",
    "mov x20, x0",
    "mov x21, x1",
    "1: mov x22, x20",
    "mov x23, #{objects}",
    "2: mov w1, #{turn}",
    "mov x0, x22",
    "mov x2, x21",
    "bl \\name\\()_send",
    "add x19, x19, x0",
    "add x22, x22, #{object}",
    "subs x23, x23, #1",
    "b.ne 2b",
    "subs x21, x21, #1",
    "b.ne 1b",
    "mov x0, x19",
    "svc #{done}",
    ".space \\name + {sender} - .",
    // Sends to the next object, and holds it meanwhile.
    "stp x29, x30, [sp, #-48]!",
    "str x21, [sp, #16]",
    "stp x20, x19, [sp, #32]",
    "mov x29, sp",
    "mov x19, x2",
    "mov w1, #{next}",
    "mov x2, #0",
    "bl \\name\\()_send",
    "mov x20, x0",
    "bl \\name\\()_retain",
    "mov w1, #{value}",
    "mov x2, x19",
    "bl \\name\\()_send",
    "mov x21, x0",
    "mov x0, x20",
    "bl \\name\\()_release",
    "add x0, x21, x19",
    "ldp x20, x19, [sp, #32]",
    "ldr x21, [sp, #16]",
    "ldp x29, x30, [sp], #48",
    "ret",
    ".space \\name + \\gap - .",
    // x0: to whom; x1: the name; x2: a number for the method.
    "\\name\\()_send:",
    "stp x29, x30, [sp, #-16]!",
    "mov x29, sp",
    "ldr x8, [x0]",
    "and x8, x8, #0x7ffffffffff8",
    "eor w9, w1, w1, lsr #3",
    "and x11, x9, #15",
    "ldr x9, [x8], #8",
    "b 2f",
    "1: add x11, x11, #1",
    "cbz x10, 3f",
    "2: and x11, x11, x9",
    "add x12, x8, x11, lsl #4",
    "ldr x10, [x12]",
    "cmp x1, x10",
    "b.ne 1b",
    "ldr x3, [x12, #8]",
    "cbz x3, 1b",
    "ldp x29, x30, [sp], #16",
    "br x3",
    "3: mov x0, #0",
    "ldp x29, x30, [sp], #16",
    "ret",
    "\\name\\()_retain:",
    "stp x29, x30, [sp, #-16]!",
    "mov x29, sp",
    "add x8, x0, #8",
    "mov w9, #1",
    "ldadd x9, x8, [x8]",
    "ldp x29, x30, [sp], #16",
    "ret",
    "\\name\\()_release:",
    "stp x29, x30, [sp, #-16]!",
    "mov x29, sp",
    "add x8, x0, #8",
    "mov x9, #-1",
    "ldaddl x9, x8, [x8]",
    "cbnz x8, 1f",
    "str xzr, [x0, #24]",
    "1: ldp x29, x30, [sp], #16",
    "ret",
    ".space \\name + \\gap + {methods} - .",
    // The next object, and three ways to give a number.
    "ldr x0, [x0, #32]",
    "ret",
    "nop",
    "nop",
    "ldr x0, [x0, #16]",
    "ret",
    "nop",
    "nop",
    "ldp x8, x9, [x0, #16]",
    "\\mix x0, x8, x9",
    "ret",
    "nop",
    "ldr x0, [x0, #24]",
    "add x0, x0, x2",
    "ret",
    "nop",
    ".endm",
    "send_code send_near, {near}, eor",
    "send_code send_far, {page}, eor",
    "send_code send_other, {page}, add",
    objects = const OBJECTS,
    object = const OBJECT,
    turn = const TURN,
    next = const NEXT,
    value = const VALUE,
    done = const DONE,
    sender = const SENDER,
    methods = const METHODS,
    near = const NEAR,
    page = const PAGE,
);
unsafe extern "C" {
    static send_near: [u32; ((NEAR + LIBRARY) / 4) as usize];
    static send_far: [u32; ((PAGE + LIBRARY) / 4) as usize];
    static send_other: [u32; ((PAGE + LIBRARY) / 4) as usize];
}

pub(crate) fn run() -> ! {
    climb(Granule::K16, main)
}

/// A page with these words at its start.
fn page_of(words: &[u32]) -> u64 {
    super::common::frame_of(0, words)
}

/// A program of the code in two pages at most, with objects of its own.
fn program(asid: u64, pages: [Option<u64>; 2], library: u64) -> Program {
    let program = Program::new(asid);
    for (at, frame) in (TEXT..).step_by(PAGE as usize).zip(pages) {
        if let Some(frame) = frame {
            program.code(at, frame);
        }
    }
    let data = fresh(1);
    let put = |at: u64, value: u64| {
        // SAFETY: a page of ours, which no program has yet.
        unsafe { reach::<u64>(data + at).write_volatile(value) };
    };
    let method = |n: u64| TEXT + library + METHODS + 16 * n;
    for class in 0..3 {
        let class_at = CLASSES + class * CLASS;
        let bucket = |place: u64, name, method| {
            put(class_at + 8 + 16 * place, name);
            put(class_at + 16 + 16 * place, method);
        };
        put(class_at, 15);
        bucket(9, VALUE, method(1 + class));
        bucket(10, TURN, TEXT + SENDER);
        bucket(7, NEXT, method(0));
    }
    for n in 0..OBJECTS {
        let class = DATA + CLASSES + class_of(n) * CLASS;
        let next = DATA + (n * 37 + 11) % OBJECTS * OBJECT;
        // An object says more than its class in the first word.
        for (word, value) in (0..).zip([class | 1 << 56, 1, n, n * 3, next]) {
            put(n * OBJECT + 8 * word, value);
        }
    }
    program.data(DATA, data);
    program
}

fn class_of(object: u64) -> u64 {
    object * 7 % 3
}

/// Sends so many rounds of messages in the program that this vCPU is in. The sum.
fn go() -> u64 {
    let mut frame = user(TEXT, DATA, GO);
    frame.sp = DATA + PAGE;
    enter(&mut frame);
    assert!(
        frame.class() == SVC && frame.esr & 0xffff == DONE,
        "the program ended by {:x} at {:x}, address {:x}",
        frame.esr,
        frame.elr,
        frame.far
    );
    frame.x[0]
}

/// What so many rounds give, with this for what the libraries do in two ways.
fn sum(rounds: u64, mix: fn(u64, u64) -> u64) -> u64 {
    let of = |round, n| {
        round
            + match class_of(n) {
                0 => n,
                1 => mix(n, n * 3),
                _ => n * 3 + round,
            }
    };
    (1..=rounds)
        .map(|round| (0..OBJECTS).map(|n| of(round, n)).sum::<u64>())
        .sum()
}

/// Until a timer's interrupt, which nobody takes.
fn sleep(milliseconds: u64) {
    set!("cntv_tval_el0", milliseconds * read!("cntfrq_el0") / 1000);
    set!("cntv_ctl_el0", 1);
    // SAFETY: interrupts are masked, so the one that ends it is taken below.
    unsafe { asm!("dsb sy", "wfi", "isb") };
    let interrupt = acknowledge();
    set!("cntv_ctl_el0", 2);
    if interrupt < NONE {
        end(interrupt);
    }
}

extern "C" fn main() {
    gic::start();
    gic::join();
    gic::mark(gic::ENABLE, VIRTUAL);
    // SAFETY: the code above, which nobody changes.
    let (near, far, other) = unsafe { (&send_near, &send_far, &send_other) };
    let page = (PAGE / 4) as usize;
    let (sender, library) = far.split_at(page);
    let near = program(1, [Some(page_of(near)), None], NEAR);
    let [sender, library, other] =
        [sender, library, &other[page..]].map(|words| Some(page_of(words)));
    let far = program(2, [sender, library], PAGE);
    let pair = [far, program(3, [sender, other], PAGE)];
    near.go_first();
    let sums: [fn(u64, u64) -> u64; 2] = [|a, b| a ^ b, |a, b| a + b];
    let parts: [([&str; 2], &[Program]); 3] = [
        (["one page", "one page, after sleep"], &[near]),
        (["two pages", "two pages, after sleep"], &[far]),
        (
            [
                "two libraries by turns",
                "two libraries by turns, after sleep",
            ],
            &pair,
        ),
    ];
    let expected: [u64; 2] = from_fn(|n| sum(GO, sums[n]));
    for (names, programs) in parts {
        let round = || {
            let since = now();
            for n in 0..(ROUNDS / GO) as usize {
                let n = n % programs.len();
                programs[n].go();
                let sum = go();
                assert!(sum == expected[n], "program {n} gave {sum:#x}");
            }
            now() - since
        };
        let since = now();
        while now() - since < RUNS * read!("cntfrq_el0") / 1000 {
            round();
        }
        for (name, sleeps) in names.into_iter().zip([0, SLEEPS]) {
            for _ in 0..sleeps {
                sleep(SLEEP);
                (0..16).for_each(|_| _ = round());
            }
            round();
            let mut samples = Samples::begin(name);
            while !samples.is_full() {
                samples.add(round(), ROUNDS * OBJECTS);
            }
            samples.tell();
        }
    }
}
