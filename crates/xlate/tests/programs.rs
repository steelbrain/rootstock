//! Random programs against the same instructions one at a time: loops with calls, branches over some of their instructions and through
//! registers, and nearly all kinds of instructions. By themselves, with an interrupt behind each host instruction, with many in one run, with
//! other registers behind one, and with every access faulting.
//!
//! `PROGRAMS=5000 PROGRAMS_FIRST=3` takes the fourth 5000 of them.
#![cfg(target_arch = "x86_64")]

#[path = "programs/wild.rs"]
mod wild;

use std::env;
use std::error::Error;

use a64_tests::block::trace;
use a64_tests::case::Case;
use a64_tests::compare::compare_program;
use a64_tests::{CODE_AT, Machine as _, Outcome, State, WINDOW_AT, WINDOW_BYTES, Window};
use by_hand::Translator;
use run_user::{Tester, features};
use state::{Features, Plan};

struct Random(u64);

impl Random {
    fn new(number: u32) -> Random {
        let mut random = Random((u64::from(number) + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        random.next();
        random
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, end: u32) -> u32 {
        ((self.next() >> 32) % u64::from(end)) as u32
    }

    fn one_in(&mut self, count: u32) -> bool {
        self.below(count) == 0
    }

    fn of<T: Copy>(&mut self, some: &[T]) -> T {
        some[self.below(some.len() as u32) as usize]
    }
}

/// macOS's is the one that counts, on this CPU, on one that has no more than its vector registers, and on an older one: what x86 has no
/// instruction for takes other code.
fn plans() -> [Plan; 4] {
    [
        Plan::for_macos(features()),
        Plan::for_macos(Features(features().0 & Features::AVX512.0)),
        Plan::for_macos(Features::default()),
        Plan::new(features()),
    ]
}

const RET: u32 = 0xd65f_03c0;
/// `stp x29, x30, [sp, #-32]!`, `ldp x29, x30, [sp], #32` and `mov x29, sp`
const PUSH: u32 = 0xa9be_7bfd;
const POP: u32 = 0xa8c2_7bfd;
const FRAME: u32 = 0x9100_03fd;
const NOP: u32 = 0xd503_201f;

/// The registers that the code works with. X0 and X1 are addresses near each other, X2 and X3 count.
struct Pool(Vec<u32>);

/// Instructions of other kinds: the bits that stay, and where registers go. The general ones are of the pool, and a base is X0, X1 or SP.
const OTHERS: &[(u32, &[Field])] = {
    use Field::{Base, D, M, N, Near, Vd, Vm, Vn, Vt2};
    &[
        (0xdac1_47e0, &[D]),              // xpacd
        (0x9a00_0000, &[D, N, M]),        // adc
        (0xba00_0000, &[D, N, M]),        // adcs
        (0x5a00_0000, &[D, N, M]),        // sbc w
        (0xfa00_0000, &[D, N, M]),        // sbcs
        (0x9ac0_0800, &[D, N, M]),        // udiv
        (0x1ac0_0c00, &[D, N, M]),        // sdiv w
        (0x9ac0_2c00, &[D, N, M]),        // ror
        (0x9bc0_7c00, &[D, N, M]),        // umulh
        (0x9b40_7c00, &[D, N, M]),        // smulh
        (0xdac0_0000, &[D, N]),           // rbit
        (0x93c0_1400, &[D, N, M]),        // extr
        (0xd53b_d060, &[D]),              // mrs tpidrro_el0
        (0xd503_3bbf, &[]),               // dmb ish
        (0xf820_1000, &[D, Base, M]),     // ldclr
        (0xb8e0_3000, &[D, Base, M]),     // ldsetal w
        (0xf820_8000, &[D, Base, M]),     // swp
        (0x3821_0000, &[D, Base]),        // ldaddb w1
        (0xc89f_fc00, &[D, Base]),        // stlr
        (0x08df_fc00, &[D, Base]),        // ldarb
        (0x3dc0_0000, &[Vd, Base, Near]), // ldr q
        (0x3d80_0000, &[Vd, Base, Near]), // str q
        (0xfd40_0000, &[Vd, Base, Near]), // ldr d
        (0x3cc1_0c20, &[Vd]),             // ldr q, [x1, #16]!
        (0x3c9f_0420, &[Vd]),             // str q, [x1], #-16
        (0xad40_0000, &[Vd, Base, Vt2]),  // ldp q
        (0xad00_0000, &[Vd, Base, Vt2]),  // stp q
        (0x6d00_0000, &[Vd, Base, Vt2]),  // stp d
        (0x4cdf_a020, &[Vd]),             // ld1 two, [x1], #32
        (0x4c00_8000, &[Vd, Base]),       // st2
        (0x9e66_0000, &[D, Vn]),          // fmov x, d
        (0x9e67_0000, &[Vd, N]),          // fmov d, x
        (0x4e08_1c00, &[Vd, N]),          // mov v.d[0], x
        (0x4e18_3c00, &[D, Vn]),          // mov x, v.d[1]
        (0x0e01_3c00, &[D, Vn]),          // umov w, v.b[0]
        (0x4e01_0c00, &[Vd, N]),          // dup 16b
        (0x4f00_e420, &[Vd]),             // movi 16b, #1
        (0x6e20_8c00, &[Vd, Vn, Vm]),     // cmeq 16b
        (0x6e20_3400, &[Vd, Vn, Vm]),     // cmhi 16b
        (0x4ea0_1c00, &[Vd, Vn, Vm]),     // orr
        (0x6e20_1c00, &[Vd, Vn, Vm]),     // eor
        (0x4ee0_8400, &[Vd, Vn, Vm]),     // add 2d
        (0x6e31_a800, &[Vd, Vn]),         // uminv b
        (0x6e30_a800, &[Vd, Vn]),         // umaxv b
        (0x6e00_2800, &[Vd, Vn, Vm]),     // ext #5
        (0x4e00_0000, &[Vd, Vn, Vm]),     // tbl
        (0x1e60_2800, &[Vd, Vn, Vm]),     // fadd d
        (0x1e20_0800, &[Vd, Vn, Vm]),     // fmul s
        (0x1f40_0000, &[Vd, Vn, Vm]),     // fmadd d, .., d0
        (0x4e60_d400, &[Vd, Vn, Vm]),     // fadd 2d
        (0x1e60_2000, &[Vn, Vm]),         // fcmp d
        (0x1e60_0c00, &[Vd, Vn, Vm]),     // fcsel d, eq
        (0x9e62_0000, &[Vd, N]),          // scvtf d, x
        (0x9e78_0000, &[D, Vn]),          // fcvtzs x, d
        // Of these the code is long on some CPUs, and works in memory.
        (0x5e00_4000, &[Vd, Vn, Vm]), // sha256h
        (0x5e00_5000, &[Vd, Vn, Vm]), // sha256h2
        (0x5e28_2800, &[Vd, Vn]),     // sha256su0
        (0x5e00_6000, &[Vd, Vn, Vm]), // sha256su1
        (0x5e00_0000, &[Vd, Vn, Vm]), // sha1c
        (0x5e00_2000, &[Vd, Vn, Vm]), // sha1m
        (0xce60_8000, &[Vd, Vn, Vm]), // sha512h
        (0xce60_8400, &[Vd, Vn, Vm]), // sha512h2
        (0xce60_8800, &[Vd, Vn, Vm]), // sha512su1
        (0x0ee0_e000, &[Vd, Vn, Vm]), // pmull, 1q
        (0x4e20_e000, &[Vd, Vn, Vm]), // pmull2, 8h
        (0x4e80_9400, &[Vd, Vn, Vm]), // sdot
        (0x4e40_0c00, &[Vd, Vn, Vm]), // fmla 8h
        (0x0e21_d800, &[Vd, Vn]),     // scvtf 2s
        (0x4ea1_d800, &[Vd, Vn]),     // frecpe 4s
        (0x4c00_0000, &[Vd, Base]),   // st4
        (0x4c40_0000, &[Vd, Base]),   // ld4
        (0x4c40_4000, &[Vd, Base]),   // ld3
    ]
};

#[derive(Clone, Copy)]
enum Field {
    D,
    N,
    M,
    Base,
    Near,
    Vd,
    Vn,
    Vm,
    Vt2,
}

fn other(random: &mut Random, pool: &Pool) -> u32 {
    let (word, fields) = random.of(OTHERS);
    // Few vector registers, so that one instruction has what another made: in the plan's homes and outside.
    let mut v = || random.of(&[0, 1, 2, 3, 7, 8, 14, 31]);
    let some = [v(), v(), v()];
    fields.iter().fold(word, |word, field| {
        word | match field {
            Field::D => random.of(&pool.0),
            Field::N => random.of(&pool.0) << 5,
            Field::M => random.of(&pool.0) << 16,
            Field::Base => random.of(&[0, 0, 1, 31]) << 5,
            Field::Near => random.below(4) << 10,
            Field::Vd => some[0],
            Field::Vn => some[1] << 5,
            Field::Vm => some[2] << 16,
            Field::Vt2 => ((some[0] + 1) % 32) << 10,
        }
    })
}

/// Instructions as numbers, with registers of the pool.
fn some(random: &mut Random, pool: &Pool, words: &mut Vec<u32>) {
    if random.one_in(4) {
        words.push(other(random, pool));
        return;
    }
    let mut x = || random.of(&pool.0);
    let [d, n, m, a] = [x(), x(), x(), x()];
    let three = m << 16 | n << 5 | d;
    let sf = random.below(2) << 31;
    let amount = random.below(if sf == 0 { 32 } else { 64 }) << 10;
    let bits = random.below(4) << 29;
    let base = random.of(&[0, 0, 1, 31]) << 5;
    let near = random.below(4);
    let word = match random.below(32) {
        0..4 => {
            0x0b00_0000 | sf | bits | random.below(3) << 22 | (amount * random.below(2)) | three
        }
        4..6 => 0x0b20_0000 | sf | bits | random.below(8) << 13 | random.below(5) << 10 | three,
        6..9 => 0x1100_0000 | sf | bits | random.below(4096) << 10 | n << 5 | d,
        9..11 => 0x0a00_0000 | sf | bits | random.below(8) << 21 | amount | three,
        11 => {
            0x1200_0000
                | sf
                | bits
                | sf >> 9
                | random.below(32) << 16
                | random.below(31) << 10
                | n << 5
                | d
        }
        12 => {
            let kind = random.of(&[0, 2, 3]) << 29;
            0x1280_0000 | sf | kind | random.below(2) << 21 | random.below(65536) << 5 | d
        }
        13..15 => {
            let kind = random.below(3) << 29;
            let most = if sf == 0 { 32 } else { 64 };
            let places = random.below(most) << 16 | random.below(most) << 10;
            0x1300_0000 | sf | sf >> 9 | kind | places | n << 5 | d
        }
        15 => 0x1380_0000 | sf | sf >> 9 | n << 16 | amount | n << 5 | d, // ror
        16..18 => {
            let kind = random.below(2) << 30 | random.below(2) << 10;
            0x1a80_0000 | sf | kind | random.below(16) << 12 | three
        }
        18 => 0x1ac0_2000 | sf | random.below(3) << 10 | three,
        19 => 0x1b00_0000 | sf | random.below(2) << 15 | a << 10 | three,
        20 => random.of(&[0x9b20_0000, 0x9ba0_0000]) | random.below(2) << 15 | a << 10 | three,
        21 => random.of(&[0x5ac0_1000, 0xdac0_1000, 0xdac0_0c00, 0x5ac0_0800]) | n << 5 | d,
        22..25 => {
            // Loads and stores of all sizes, some with a sign.
            let (size, kind) = random.of(&[
                (0, 0),
                (0, 1),
                (0, 2),
                (0, 3),
                (1, 0),
                (1, 1),
                (1, 3),
                (2, 0),
                (2, 1),
                (2, 2),
                (3, 0),
                (3, 1),
                (3, 0),
                (3, 1),
            ]);
            0x3900_0000 | size << 30 | kind << 22 | near << 10 | base | d
        }
        25 | 26 if d != n => {
            let kind = random.of(&[
                0xa900_0000,
                0xa940_0000,
                0x2900_0000,
                0x2940_0000,
                0x6940_0000,
            ]);
            kind | near << 15 | n << 10 | base | d
        }
        27 => {
            // With an index, or with X1 going a little further.
            if random.one_in(2) {
                words.push(0x9240_0800 | n << 5 | d); // and d, n, #7
                words.push(random.of(&[0xf860_7800, 0xf820_7800, 0xb860_4800]) | d << 16 | m);
                return;
            }
            let by = random.of(&[8, 0x1f8]) << 12;
            let kind = random.of(&[0xf840_0400, 0xf840_0c00, 0xf800_0400, 0xf800_0c00]);
            kind | by | 1 << 5 | d
        }
        28 => random.of(&[0xf820_0000, 0xb820_0000, 0xc8a0_7c00, 0x88a0_7c00]) | m << 16 | d,
        29 => 0x1000_0000 | random.below(64) << 5 | d, // adr
        30 => 0xd503_233f,                             // paciasp
        _ => 0xf940_0000 | near << 10 | base | d,
    };
    words.push(word);
}

/// A comparison and some on the condition of the one before, which are often equal or near.
fn conditions(random: &mut Random, pool: &Pool, words: &mut Vec<u32>) {
    let mut x = || random.of(&pool.0);
    let [n, m, d] = [x(), x(), x()];
    if random.one_in(2) {
        words.push(0x9240_0400 | n << 5 | n); // and n, n, #3
    }
    let sf = random.below(2) << 31;
    words.push(match random.below(4) {
        0 => 0x6b00_001f | sf | m << 16 | n << 5, // cmp
        1 => 0x3100_001f | sf | random.below(4) << 10 | n << 5, // cmn #
        2 => 0x6a00_001f | sf | m << 16 | n << 5, // tst
        _ => 0x7100_001f | sf | random.below(4) << 10 | n << 5, // cmp #
    });
    for _ in 0..1 + random.below(4) {
        let (n, m) = (random.of(&pool.0), random.of(&pool.0));
        let (sf, sub) = (random.below(2) << 31, random.below(4).min(1) << 30);
        let with = if random.one_in(2) {
            1 << 11 | random.below(4) << 16
        } else {
            m << 16
        };
        let rest = random.below(15) << 12 | random.below(16);
        words.push(0x3a40_0000 | sf | sub | with | n << 5 | rest);
        if random.one_in(6) {
            some(random, pool, words);
        }
    }
    let cond = random.below(14) << 12;
    if random.one_in(2) {
        words.push(0x9a80_0000 | cond | random.below(2) << 10 | m << 16 | n << 5 | d); // csel, csinc
    }
}

/// Some instructions, with branches over a few of them.
fn body(random: &mut Random, pool: &Pool, count: u32, words: &mut Vec<u32>) {
    for _ in 0..count {
        if random.one_in(12) {
            conditions(random, pool, words);
        }
        if random.one_in(5) {
            let mut over = Vec::new();
            for _ in 0..1 + random.below(3) {
                some(random, pool, &mut over);
            }
            let far = (over.len() as u32 + 1) << 5;
            let (t, bit) = (random.of(&pool.0), random.below(8));
            words.push(match random.below(3) {
                0 => 0x3600_0000 | random.below(2) << 24 | bit << 19 | far | t, // tbz, tbnz
                1 => 0x3400_0000 | random.below(2) << 31 | random.below(2) << 24 | far | t, // cbz, cbnz
                _ => 0x5400_0000 | far | random.below(14), // b.cond
            });
            words.extend(over);
        }
        some(random, pool, words);
    }
}

/// A loop that calls functions, some through a register.
fn program(number: u32) -> Case {
    let random = &mut Random::new(number);
    let mut general: Vec<u32> = (4..16).chain(19..29).collect();
    let count = 3 + random.below(14);
    let pool = (0..count).map(|_| general.swap_remove(random.below(general.len() as u32) as usize));
    let pool = Pool(pool.collect());
    let mut words = vec![0xd280_0002 | (3 + random.below(6)) << 5]; // mov x2, #
    let mut calls: Vec<(usize, usize)> = Vec::new();
    let head = words.len();
    let parts = 1 + random.below(3);
    for _ in 0..parts {
        let some = random.below(10);
        body(random, &pool, some, &mut words);
        match random.below(6) {
            0 | 1 => {
                calls.push((words.len(), random.below(3) as usize));
                words.push(0x9400_0000);
            }
            2 => {
                // One of two functions, by a bit.
                for register in [16, 17] {
                    calls.push((words.len(), random.below(3) as usize));
                    words.push(0x1000_0000 | register);
                }
                words.push(0xf240_0000 | random.of(&pool.0) << 5 | 31); // tst x, #1
                words.push(0x9a91_1210); // csel x16, x16, x17, ne
                words.push(0xd63f_0200); // blr x16
            }
            3 => {
                // A loop in the loop.
                words.push(0xd280_0003 | (1 + random.below(3)) << 5);
                let start = words.len();
                let some = 1 + random.below(4);
                body(random, &pool, some, &mut words);
                words.push(0xf100_0463); // subs x3, x3, #1
                words.push(back(0x5400_0001, words.len(), start));
            }
            _ => {}
        }
    }
    let ends = random.below(3);
    if ends == 0 {
        words.push(0xd100_0442); // sub x2, x2, #1
        words.push(back(0xb500_0002, words.len(), head));
    } else {
        words.push(0xf100_0442); // subs x2, x2, #1
        words.push(back(0x5400_0001, words.len(), head));
    }
    let end = words.len();
    words.push(0);
    let mut functions = Vec::new();
    for _ in 0..3 {
        functions.push(words.len());
        let some = random.below(8);
        if random.one_in(2) {
            words.extend([PUSH, FRAME]);
            body(random, &pool, some, &mut words);
            words.push(POP);
        } else {
            body(random, &pool, some, &mut words);
        }
        words.push(RET);
    }
    for (at, function) in calls {
        let far = (functions[function] - at) as u32;
        words[at] |= if words[at] >> 24 == 0x94 {
            far
        } else {
            far << 5
        };
    }
    // More words than these may run longer.
    words.resize(words.len().max(120), NOP);
    words[end] = 0x1400_0000 | (words.len() - end) as u32;
    let mut state = State {
        x: std::array::from_fn(|_| {
            let x = random.next();
            if random.one_in(3) { x % 64 } else { x }
        }),
        sp: WINDOW_AT + 0x2000 + 16 * u64::from(random.below(4)),
        pc: CODE_AT,
        nzcv: random.below(16) << 28,
        v: std::array::from_fn(|_| u128::from(random.next()) << 64 | u128::from(random.next())),
        fpcr: 0,
        fpsr: 0,
    };
    // Some have a tag, which the first access finds out.
    let tag = if number % 8 == 5 { 0x5a << 56 } else { 0 };
    let near = tag | (WINDOW_AT + 0x1000 + 8 * u64::from(random.below(100)));
    (state.x[0], state.x[1]) = (near, near + 8 * u64::from(random.below(5)));
    if random.one_in(8) {
        state.x[1] = state.sp;
    }
    let mut memory = Box::new([0; WINDOW_BYTES]);
    memory.fill_with(|| random.next() as u8);
    Case {
        words,
        state,
        memory,
    }
}

/// A branch at `at` to `start`, before it.
fn back(word: u32, at: usize, start: usize) -> u32 {
    let far = (start as u32).wrapping_sub(at as u32) & 0x7_ffff;
    word | far << 5
}

fn number(name: &str) -> Result<Option<u32>, Box<dyn Error>> {
    let value = env::var(name).ok();
    Ok(value.map(|value| value.parse()).transpose()?)
}

/// How many programs of each kind there are for a plan, and the number of the first one.
fn those(each: u32) -> Result<std::ops::Range<u32>, Box<dyn Error>> {
    let count = number("PROGRAMS")?.unwrap_or(25).saturating_mul(each);
    let first = number("PROGRAMS_FIRST")?.unwrap_or(0).wrapping_mul(count);
    Ok(first..first.saturating_add(count))
}

#[test]
fn a_program_does_what_its_instructions_do() -> Result<(), Box<dyn Error>> {
    for plan in plans() {
        let mut tester = Tester::new(Translator::new(plan.clone()), plan.clone())?;
        let mut wrong = 0;
        for number in those(1)? {
            let Some(what) = compare_program(&mut tester, &program(number)) else {
                continue;
            };
            wrong += 1;
            if wrong < 3 {
                println!("{number}, plan {}: {what}", plan.id);
            }
        }
        assert_eq!(wrong, 0, "see above");
    }
    Ok(())
}

/// Many more of these programs, by themselves alone, which takes a hundredth of the time. A nightly run tries others each time.
/// `PROGRAMS=1 PROGRAMS_FIRST=N`, as it says of a wrong one, runs that and 39 more.
#[test]
fn many_programs_end_as_their_instructions_do() -> Result<(), Box<dyn Error>> {
    const EACH: u32 = 40;
    let mut wrong = 0;
    for plan in plans() {
        let mut tester = Tester::new(Translator::new(plan.clone()), plan.clone())?;
        for number in those(EACH)? {
            let case = program(number);
            let Some(trace) = trace(&mut tester, &case, true) else {
                continue;
            };
            if trace.outcome != Outcome::Done {
                continue;
            }
            let (mut state, mut memory) = (case.state, case.memory.clone());
            let mut window = Window {
                at: WINDOW_AT,
                bytes: &mut memory,
            };
            let outcome = tester.run(&case.words, &mut state, &mut window);
            let its = &trace.state;
            let is_right = outcome == Outcome::Done
                && (state.x, state.sp, state.v) == (its.x, its.sp, its.v)
                && memory == trace.memory;
            if !is_right {
                wrong += 1;
                let (plan, first) = (plan.id, number / EACH);
                println!(
                    "program {number}, plan {plan}: ends otherwise (PROGRAMS=1 PROGRAMS_FIRST={first})"
                );
            }
        }
    }
    assert_eq!(wrong, 0, "see above");
    Ok(())
}
