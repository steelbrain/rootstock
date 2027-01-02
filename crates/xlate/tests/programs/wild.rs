//! Programs with what those of `programs.rs` leave out: registers that are ZR, addresses that are not aligned or overlap, new bases,
//! exclusives, all atomics, chains of comparisons, and ways that other registers led to.

use super::*;
const B: u32 = 1 << 22;

fn reg(random: &mut Random, pool: &Pool) -> u32 {
    if random.one_in(9) {
        31
    } else {
        random.of(&pool.0)
    }
}

/// Few registers and few values, so that sums are made of sums and die at once.
fn one(random: &mut Random, pool: &Pool, words: &mut Vec<u32>) {
    let mut r = || reg(random, pool);
    let (mut d, n, m, a) = (r(), r(), r(), r());
    if random.one_in(3) && n != 31 {
        d = n;
    }
    let real = random.of(&pool.0);
    let other = random.of(&pool.0);
    let sf = random.below(2) << 31;
    let three = m << 16 | n << 5 | d;
    let base = random.of(&[0, 0, 1, 1, 29, 31]) << 5;
    let moving = random.of(&[0, 1]) << 5;
    let cond = random.below(16) << 12;
    let amount = random.below(if sf == 0 { 32 } else { 64 }) << 10;
    let small = random.of(&[1, 2, 4, 8, 8, 16, 0x20, 0xfff]) << 10;
    let imm9 = random.of(&[0u32, 1, 4, 7, 8, 8, 16, 0x1f8, 0x1fc, 0x1ff, 0x1f0]) << 12;
    let (low, literal) = (random.of(&[0u32, 1]), random.below(8) << 5);
    let word = match random.below(64) {
        0..8 => 0x1100_0000 | sf | random.below(2) << 30 | small | n << 5 | real,
        8 | 9 => 0x3100_0000 | sf | random.below(2) << 30 | small | n << 5 | d,
        10 => 0xaa00_03e0 & !(1 << 31) | sf | m << 16 | real,
        11 => {
            0x0b00_0000
                | sf
                | random.below(4) << 29
                | random.below(3) << 22
                | (amount * random.below(2))
                | three
        }
        12 => {
            let s = random.below(2) << 29;
            let d = if s == 0 { real } else { d };
            0x0b20_0000
                | sf
                | random.below(2) << 30
                | s
                | random.below(8) << 13
                | random.below(5) << 10
                | m << 16
                | n << 5
                | d
        }
        13..15 => {
            0x0a00_0000
                | sf
                | random.below(4) << 29
                | random.below(8) << 21
                | (amount * random.below(2))
                | three
        }
        15 => {
            0x1200_0000
                | sf
                | random.below(4) << 29
                | sf >> 9
                | random.below(32) << 16
                | random.below(31) << 10
                | n << 5
                | real
        }
        16..19 => {
            let op = random.below(6);
            let op = if sf == 0 && op == 3 { 2 } else { op };
            0x5ac0_0000 | sf | op << 10 | n << 5 | d
        }
        19 | 20 => {
            let most = if sf == 0 { 32 } else { 64 };
            0x1300_0000
                | sf
                | sf >> 9
                | random.below(3) << 29
                | random.below(most) << 16
                | random.below(most) << 10
                | n << 5
                | d
        }
        21 => {
            0x1380_0000
                | sf
                | sf >> 9
                | random.of(&[n, m]) << 16
                | (amount * random.below(2))
                | n << 5
                | d
        }
        22..25 => 0x1a80_0000 | sf | random.below(2) << 30 | random.below(2) << 10 | cond | three,
        25 => 0x1ac0_2000 | sf | random.below(4) << 10 | three,
        26 => 0x1b00_0000 | sf | random.below(2) << 15 | a << 10 | three,
        27 => random.of(&[0x9b20_0000, 0x9ba0_0000]) | random.below(2) << 15 | a << 10 | three,
        28 | 29 => 0x1a00_0000 | sf | random.below(4) << 29 | three,
        30..34 => {
            // LDR, STR and their unscaled forms.
            let (size, kind) = random.of(&[
                (0, 0),
                (0, 1),
                (0, 2),
                (0, 3),
                (1, 0),
                (1, 1),
                (1, 2),
                (1, 3),
                (2, 0),
                (2, 1),
                (2, 2),
                (3, 0),
                (3, 1),
            ]);
            0x3800_0000 | size << 30 | kind << 22 | imm9 | base | d
        }
        34..37 => {
            let imm9 = random.of(&[0u32, 8, 8, 16, 0x1f8, 0x1f0, 4, 0x1fc]) << 12;
            let mode = random.of(&[0x400, 0xc00]);
            random.of(&[
                0xf800_0000,
                0xf840_0000,
                0xb800_0000,
                0xb840_0000,
                0x3880_0000,
            ]) | mode
                | imm9
                | moving
                | d
        }
        37 | 38 => {
            words.push(0x9240_0c00 | n << 5 | real); // and real, n, #15
            if random.one_in(3) {
                words.push(0xd100_2000 | real << 5 | real); // sub real, real, #8
            }
            let (size, kind) = random.of(&[
                (0, 0),
                (0, 1),
                (1, 1),
                (2, 0),
                (2, 1),
                (2, 2),
                (3, 0),
                (3, 1),
            ]);
            let how = random.of(&[2, 3, 6, 7]) << 13 | random.below(2) << 12;
            0x3820_0800
                | size << 30
                | kind << 22
                | real << 16
                | how
                | random.of(&[0, 1]) << 5
                | other
        }
        39..43 => {
            // Pairs, also with a new base.
            let kind = random.of(&[
                0xa800_0000,
                0xa840_0000,
                0x2800_0000,
                0x2840_0000,
                0x6840_0000,
            ]);
            let mode = random.of(&[2, 2, 1, 3]) << 23;
            let far = random.of(&[0u32, 1, 2, 0x7f, 0x7e]) << 15;
            let base = if mode == 2 << 23 { base } else { moving };
            if kind & B != 0 && a == d {
                return;
            }
            kind | mode | far | a << 10 | base | d
        }
        43..46 => {
            let op = random.of(&[0, 1, 2, 3, 4, 5, 6, 7, 8]) << 12;
            0x3820_0000
                | random.below(4) << 30
                | random.below(4) << 22
                | m << 16
                | op
                | random.of(&[0, 1]) << 5
                | d
        }
        46 | 47 => {
            0x08a0_7c00
                | random.below(4) << 30
                | random.below(2) << 22
                | random.below(2) << 15
                | m << 16
                | random.of(&[0, 1]) << 5
                | d
        }
        48 => {
            0x0820_7c00
                | random.below(2) << 30
                | random.of(&[4, 6, 8, 20]) << 16
                | random.of(&[4, 10, 12, 22])
                | random.of(&[0, 1]) << 5
        }
        49 => {
            let size = random.below(4) << 30;
            words.push(0x085f_7c00 | size | random.below(2) << 15 | base | real);
            if random.one_in(2) {
                words.push(0x9100_0400 | real << 5 | real);
            }
            if other == real {
                return;
            }
            0x0800_7c00 | size | other << 16 | base | real
        }
        50 => {
            let size = random.below(4) << 30;
            random.of(&[0x089f_fc00, 0x08df_fc00, 0x38bf_c000]) | size | base | d
        }
        51 => random.of(&[
            0xd503_3bbf,
            0xd503_39bf,
            0xd503_3abf,
            0xd503_3fdf,
            0xd503_245f,
        ]),
        52 => random.of(&[
            0xd53b_4200 | real,
            0xd500_401f,
            0xd53b_4420 | real,
            0xd53b_4400 | real,
            0xd53b_00e0 | real,
        ]),
        53 => {
            random.of(&[0x1000_0000, 0x9000_0000])
                | random.below(4) << 29
                | random.below(8) << 5
                | real
        }
        54 => {
            let wide = random.below(if sf == 0 { 2 } else { 4 }) << 21;
            0x1280_0000
                | sf
                | random.of(&[0, 2, 3]) << 29
                | wide
                | random.of(&[0, 1, 0xffff, 0x8000]) << 5
                | d
        }
        55 => random.of(&[
            0xdac1_47e0 | real,
            0xdac1_43e0 | real,
            0x9ac0_3000 | three,
            0xdac1_0000 | n << 5 | real,
            0xdac1_1800 | n << 5 | real,
            0xf980_0000 | base,
            0x5800_0000 | literal | d,
            0x1800_0000 | literal | d,
            0x9800_0000 | literal | d,
            0xd50b_7420 | low,
        ]),
        56 | 57 => {
            // A comparison of numbers, and who goes by it.
            let mut f = || random.of(&[0, 1, 2, 3, 8, 14]);
            let [fd, fn_, fm] = [f(), f(), f()];
            let kind = random.below(2) << 22;
            words.push(0x1e20_2000 | kind | fm << 16 | fn_ << 5 | random.of(&[0, 0, 8, 16]));
            if random.one_in(2) {
                let (x, y) = if random.one_in(2) {
                    (fn_, fm)
                } else {
                    (fm, fn_)
                };
                words.push(0x1e20_0c00 | kind | y << 16 | cond | x << 5 | fd);
                if random.one_in(2) {
                    words.push(0x7100_001f | random.of(&pool.0) << 5);
                }
                return;
            }
            0x1a9f_07e0 | sf | cond | real
        }
        58 => {
            let mut f = || random.of(&[0, 1, 2, 3]);
            let [fd, fn_, fm] = [f(), f(), f()];
            words.push(0x1e60_0400 | fm << 16 | cond & 0xe000 | fn_ << 5 | random.below(16));
            0x1e60_0c00 | fm << 16 | cond | fn_ << 5 | fd
        }
        59 => {
            // Vectors, also with a new base.
            let vector = random.of(&[0, 1, 2, 3, 8, 14]);
            let kind = random.of(&[
                0x3c80_0000,
                0x3cc0_0000,
                0xfc00_0000,
                0xfc40_0000,
                0x3c40_0000,
                0xbc00_0000,
                0x7c40_0000,
            ]);
            let (mode, base) = random.of(&[(0, base), (0x400, moving), (0xc00, moving)]);
            kind | imm9 | mode | base | vector
        }
        60 => {
            let vector = random.of(&[0, 2, 8]);
            let kind = random.of(&[
                0xac00_0000,
                0xac40_0000,
                0x6c00_0000,
                0x6c40_0000,
                0x2c40_0000,
            ]);
            let (mode, base) = random.of(&[(2, base), (1, moving), (3, moving)]);
            kind | mode << 23
                | random.of(&[0u32, 1, 0x7f]) << 15
                | (vector + 1) << 10
                | base
                | vector
        }
        61 => {
            random.of(&[0x4e28_4800, 0x4e28_6800, 0x4e28_5800, 0x4e28_7800])
                | random.of(&[0, 1, 2]) << 5
                | random.of(&[0, 1, 2])
        }
        62 => random.of(&[
            0x9100_2000 | low << 5 | 1, // add x1, x0 or x1, #8
            0xd100_2000 | low << 5,     // sub x0, x0 or x1, #8
            0x9100_03e1,                // mov x1, sp
            0x9100_03fd,                // mov x29, sp
            0x9100_401d,                // add x29, x0, #16
            0x9100_1021,                // add x1, x1, #4
        ]),
        _ => {
            some(random, pool, words);
            return;
        }
    };
    words.push(word);
}

fn chain(random: &mut Random, pool: &Pool, words: &mut Vec<u32>) {
    let [n, m, d] = [(); 3].map(|()| reg(random, pool));
    if random.one_in(2) && n != 31 {
        words.push(0x9240_0400 | n << 5 | n);
    }
    let sf = random.below(2) << 31;
    words.push(match random.below(6) {
        0 => 0x6b00_001f | sf | m << 16 | n << 5,
        1 => 0x3100_001f | sf | random.below(4) << 10 | n << 5,
        2 => 0x6a00_001f | sf | m << 16 | n << 5,
        3 => 0x2b00_0000 | sf | m << 16 | n << 5 | d,
        4 => 0x3a00_0000 | sf | random.below(2) << 30 | m << 16 | n << 5 | d,
        _ => 0x7100_001f | sf | random.below(4) << 10 | n << 5,
    });
    for _ in 0..1 + random.below(4) {
        let (n, m) = (reg(random, pool), reg(random, pool));
        let (sf, sub) = (random.below(2) << 31, random.below(4).min(1) << 30);
        let with = if random.one_in(2) {
            1 << 11 | random.of(&[0, 1, 2, 31]) << 16
        } else {
            m << 16
        };
        words.push(
            0x3a40_0000 | sf | sub | with | n << 5 | random.below(16) << 12 | random.below(16),
        );
        if random.one_in(5) {
            one(random, pool, words);
        }
    }
    match random.below(5) {
        0 => words.push(
            0x9a80_0000
                | random.below(16) << 12
                | random.below(2) << 30
                | random.below(2) << 10
                | m << 16
                | n << 5
                | d,
        ),
        1 => words.push(0xd53b_4200 | random.of(&pool.0)),
        2 => words.push(0x9a00_0000 | random.below(4) << 29 | m << 16 | n << 5 | d),
        _ => {}
    }
}

fn wild_body(random: &mut Random, pool: &Pool, count: u32, words: &mut Vec<u32>) {
    for _ in 0..count {
        if random.one_in(10) {
            chain(random, pool, words);
        }
        if random.one_in(5) {
            let mut over = Vec::new();
            for _ in 0..1 + random.below(3) {
                one(random, pool, &mut over);
            }
            let far = (over.len() as u32 + 1) << 5;
            let t = reg(random, pool);
            let bit = random.of(&[0, 1, 2, 7, 31, 32, 33, 47, 63]);
            words.push(match random.below(3) {
                0 => {
                    0x3600_0000
                        | random.below(2) << 24
                        | (bit & 31) << 19
                        | (bit >> 5) << 31
                        | far
                        | t
                }
                1 => 0x3400_0000 | random.below(2) << 31 | random.below(2) << 24 | far | t,
                _ => 0x5400_0000 | far | random.below(16),
            });
            words.extend(over);
        }
        one(random, pool, words);
    }
}

/// Whether a program's loop begins with a jump.
fn jumps_first(number: u32) -> bool {
    number % 5 < 2
}

/// A jump through a register to one of three places, by how many turns are left.
fn jump(random: &mut Random, pool: &Pool, words: &mut Vec<u32>) {
    let start = words.len();
    words.extend([
        0x1000_0010, // adr x16, the first
        0x1000_0011, // adr x17, the second
        0xf240_005f, // tst x2, #1
        0x9a91_1210, // csel x16, x16, x17, ne
        0x1000_0011, // adr x17, the third
        0xf27f_005f, // tst x2, #2
        0x9a91_1210,
        random.of(&[0xd61f_0200, 0xd61f_0200, 0xd65f_0200]), // br x16, ret x16
    ]);
    for at in [0, 1, 4] {
        words[start + at] |= ((words.len() - start - at) as u32) << 5;
        let some = random.below(4);
        wild_body(random, pool, some, words);
    }
}

fn wild_program(number: u32) -> Case {
    let random = &mut Random::new(number ^ 0x5bd1_e995);
    let mut general: Vec<u32> = (4..16).chain(19..29).collect();
    let count = 2 + random.below(14);
    let pool = (0..count).map(|_| general.swap_remove(random.below(general.len() as u32) as usize));
    let pool = Pool(pool.collect());
    let mut words = vec![0xd280_0002 | (3 + random.below(6)) << 5];
    let mut calls: Vec<(usize, usize)> = Vec::new();
    let head = words.len();
    if jumps_first(number) {
        jump(random, &pool, &mut words);
    }
    for _ in 0..1 + random.below(3) {
        let some = random.below(12);
        wild_body(random, &pool, some, &mut words);
        if random.one_in(if jumps_first(number) { 3 } else { 9 }) {
            // msr tpidr_el0
            words.push(0xd51b_d040 | random.of(&pool.0));
        }
        match random.below(7) {
            6 => jump(random, &pool, &mut words),
            0 | 1 => {
                calls.push((words.len(), random.below(3) as usize));
                words.push(0x9400_0000);
            }
            2 => {
                for register in [16, 17] {
                    calls.push((words.len(), random.below(3) as usize));
                    words.push(0x1000_0000 | register);
                }
                words.push(0xf240_0000 | random.of(&pool.0) << 5 | 31);
                words.push(0x9a91_1210);
                words.push(random.of(&[0xd63f_0200, 0xd73f_0a11])); // blr, blraa
            }
            3 => {
                words.push(0xd280_0003 | (1 + random.below(3)) << 5);
                let start = words.len();
                let some = 1 + random.below(5);
                wild_body(random, &pool, some, &mut words);
                words.push(0xf100_0463);
                words.push(back(0x5400_0001, words.len(), start));
            }
            _ => {}
        }
    }
    if random.below(3) == 0 {
        words.push(0xd100_0442);
        words.push(back(0xb500_0002, words.len(), head));
    } else {
        words.push(0xf100_0442);
        words.push(back(0x5400_0001, words.len(), head));
    }
    let end = words.len();
    words.push(0);
    let mut functions = Vec::new();
    for _ in 0..3 {
        functions.push(words.len());
        let some = random.below(8);
        match random.below(4) {
            0 | 1 => {
                words.extend([PUSH, FRAME]);
                wild_body(random, &pool, some, &mut words);
                words.push(POP);
            }
            2 => {
                words.push(0xd100_83ff); // sub sp, sp, #32
                wild_body(random, &pool, some, &mut words);
                words.push(0x9100_83ff);
            }
            _ => wild_body(random, &pool, some, &mut words),
        }
        words.push(random.of(&[RET, RET, 0xd65f_0fff])); // retab
    }
    for (at, function) in calls {
        let far = (functions[function] - at) as u32;
        words[at] |= if words[at] >> 24 == 0x94 {
            far
        } else {
            far << 5
        };
    }
    words.resize(words.len().max(120), NOP);
    words[end] = 0x1400_0000 | (words.len() - end) as u32;
    let mut state = State {
        x: std::array::from_fn(|_| {
            let x = random.next();
            match random.below(8) {
                0..3 => x % 64,
                3 => (x % 5).wrapping_sub(2),
                4 => u64::from(x as u32),
                _ => x,
            }
        }),
        sp: WINDOW_AT + 0x2000 + 16 * u64::from(random.below(4)),
        pc: CODE_AT,
        nzcv: random.below(16) << 28,
        v: std::array::from_fn(|_| u128::from(random.next()) << 64 | u128::from(random.next())),
        fpcr: 0,
        fpsr: 0,
    };
    for v in &mut state.v[..4] {
        if random.one_in(2) {
            let f = |random: &mut Random| {
                random
                    .of(&[0.0f64, 1.0, -1.0, 2.5, f64::NAN, 1.0])
                    .to_bits()
            };
            *v = u128::from(f(random)) << 64 | u128::from(f(random));
        }
    }
    let near = WINDOW_AT + 0x1000 + 8 * u64::from(random.below(100));
    (state.x[0], state.x[1]) = (near, near + 8 * u64::from(random.below(5)));
    state.x[29] = random.of(&[near, near + 8, state.sp]);
    if random.one_in(8) {
        state.x[1] = state.sp;
    }
    if random.one_in(5) {
        state.x[0] += u64::from(random.below(16));
    }
    if random.one_in(8) {
        // At the end of a page, and of the window.
        state.x[1] =
            WINDOW_AT + random.of(&[0x1000, 0x2000, 0x3000, 0x4000]) - u64::from(random.below(40));
    }
    let mut memory = Box::new([0; WINDOW_BYTES]);
    memory.fill_with(|| random.next() as u8);
    Case {
        words,
        state,
        memory,
    }
}

#[test]
fn a_program_of_all_kinds_does_what_its_instructions_do() -> Result<(), Box<dyn Error>> {
    for plan in plans() {
        let mut tester = Tester::new(Translator::new(plan.clone()), plan.clone())?;
        let mut wrong = 0;
        for number in those(1)? {
            let Some(what) = compare_program(&mut tester, &wild_program(number)) else {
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
